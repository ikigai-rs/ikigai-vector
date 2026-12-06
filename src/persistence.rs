//! The flat index's member list and embeddings are one atomic snapshot at a host mount.
//! A single digest partitions the embedding table and each member points to a text hash.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::sync::{Arc, OnceLock};

use ikigai_core::{ArgRef, ContentId, Error, Invocation, Request, Result, Verb};
use serde::{Deserialize, Serialize};

use crate::index::rebuild_hint;
use crate::{
    iri, sha256_hex, Declaration, Flat, IndexState, FLAT, MAX_K_LIMIT, MODEL_DIGEST_PREFIX,
    STATE_PREFIX,
};

const VERSION: &[u8] = b"ikigai-vector-state 1\n";
/// The maximum encoded snapshot size, including its version and checksum.
pub const MAX_STATE_BYTES: usize = 64 * 1024 * 1024;

pub(crate) enum Stored {
    Unmounted,
    Missing,
    File(ContentId, State),
}

#[derive(Clone)]
pub(crate) enum State {
    Ready(Arc<Snapshot>),
    Retired,
    Corrupt,
    Oversize,
}

impl Stored {
    pub(crate) fn mounted(&self) -> bool {
        !matches!(self, Self::Unmounted)
    }

    pub(crate) fn snapshot(&self, n: &str) -> Result<Option<&Arc<Snapshot>>> {
        match self {
            Self::File(_, State::Ready(snapshot)) => Ok(Some(snapshot)),
            Self::File(_, State::Corrupt) => Err(unreadable(n)),
            Self::File(_, State::Oversize) => Err(too_large(n)),
            _ => Ok(None),
        }
    }
}

fn unreadable(n: &str) -> Error {
    Error::Endpoint(format!(
        "the stored state of index `{n}` cannot be read; {} to repair it",
        rebuild_hint(n)
    ))
}

fn too_large(n: &str) -> Error {
    Error::Endpoint(format!(
        "the stored state of index `{n}` exceeds {MAX_STATE_BYTES} bytes; use fewer members or lower-dimensional embeddings, or {} to replace it",
        rebuild_hint(n)
    ))
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Snapshot {
    index: String,
    model: String,
    provider: Option<String>,
    dimensions: usize,
    max_k: u32,
    pub(crate) digest: Option<String>,
    pub(crate) members: BTreeMap<String, String>,
    embeddings: BTreeMap<String, Vec<f32>>,
    #[serde(skip)]
    flat: Arc<OnceLock<IndexState>>,
}

impl Snapshot {
    pub(crate) fn empty(d: &Declaration) -> Self {
        Self {
            index: d.index.clone(),
            model: d.model.clone(),
            provider: d.provider.clone(),
            dimensions: d.dimensions,
            max_k: d.max_k,
            digest: None,
            members: BTreeMap::new(),
            embeddings: BTreeMap::new(),
            flat: Arc::default(),
        }
    }

    pub(crate) fn declaration(&self) -> Declaration {
        Declaration {
            index: self.index.clone(),
            backend: FLAT.to_string(),
            model: self.model.clone(),
            provider: self.provider.clone(),
            dimensions: self.dimensions,
            max_k: self.max_k,
            triples: Vec::new(),
        }
    }

    pub(crate) fn set_max_k(&mut self, max_k: u32) {
        self.max_k = max_k;
        self.flat = Arc::default();
    }

    pub(crate) fn insert(&mut self, passage: &str, hash: String, vector: Vec<f32>) -> Result<()> {
        self.flat = Arc::default();
        self.embeddings.insert(hash.clone(), vector);
        if let Some(old) = self.members.insert(passage.to_string(), hash) {
            self.prune(&old);
        }
        if self.embeddings.len() > MAX_STATE_BYTES / std::mem::size_of::<f32>() / self.dimensions {
            return Err(too_large(&self.index));
        }
        Ok(())
    }

    pub(crate) fn remove(&mut self, passage: &str) -> bool {
        let Some(hash) = self.members.remove(passage) else {
            return false;
        };
        self.flat = Arc::default();
        self.prune(&hash);
        true
    }

    fn prune(&mut self, hash: &str) {
        if !self.members.values().any(|h| h == hash) {
            self.embeddings.remove(hash);
        }
    }

    pub(crate) fn embedding(&self, hash: &str) -> Option<&[f32]> {
        self.embeddings.get(hash).map(Vec::as_slice)
    }

    // Call only after check_digest, or after writing the state with that verified digest.
    pub(crate) fn state(&self) -> &IndexState {
        self.flat.get_or_init(|| {
            let mut backend = Flat::factory()(self.dimensions);
            for (passage, hash) in &self.members {
                backend.insert(passage, &self.embeddings[hash]);
            }
            IndexState {
                declaration: self.declaration(),
                digest: self.digest.clone(),
                backend,
            }
        })
    }

    pub(crate) async fn check_digest(&self, inv: &Invocation<'_>) -> Result<()> {
        if let Some(held) = &self.digest {
            self.check_against(inv, held).await?;
        }
        Ok(())
    }

    pub(crate) async fn check_against(&self, inv: &Invocation<'_>, held: &str) -> Result<()> {
        let n = &self.index;
        let mut req = Request::new(Verb::Source, iri(&format!("{MODEL_DIGEST_PREFIX}{n}"))?)
            .with_arg("model", ArgRef::Inline(self.model.as_bytes().to_vec()));
        if let Some(provider) = &self.provider {
            req = req.with_arg("provider", ArgRef::Inline(provider.as_bytes().to_vec()));
        }
        let unavailable = || {
            Error::Endpoint(format!(
            "the current model digest of index `{n}` is unavailable; check its model digest mount"
        ))
        };
        let repr = match inv.issue(req).await {
            Ok(repr) => repr,
            Err(e @ (Error::Denied(_) | Error::DepthExceeded { .. })) => return Err(e),
            Err(_) => return Err(unavailable()),
        };
        let got = std::str::from_utf8(&repr.bytes)
            .map_err(|_| unavailable())?
            .trim();
        if !valid_digest(got) {
            return Err(unavailable());
        }
        if got != held {
            return Err(Error::Conflict(format!(
                "index `{n}` holds vectors from model {} digest {held}, but the current digest is \
                 {got}; vectors from two digests are never compared, so {}",
                self.model,
                rebuild_hint(n)
            )));
        }
        Ok(())
    }
}

fn valid_digest(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && value.bytes().all(|b| b.is_ascii_graphic())
}

fn decode(n: &str, bytes: &[u8]) -> Option<State> {
    let rest = bytes.strip_prefix(VERSION)?;
    let (checksum, body) = rest.split_at_checked(64)?;
    let body = body.strip_prefix(b"\n")?;
    if checksum != sha256_hex(body).as_bytes() {
        return None;
    }
    let Some(snap) = serde_json::from_slice::<Option<Snapshot>>(body).ok()? else {
        return Some(State::Retired);
    };
    if snap.index != n
        || crate::declaration::check_model(&snap.model).is_err()
        || !(1..=65536).contains(&snap.dimensions)
        || !(1..=MAX_K_LIMIT).contains(&snap.max_k)
        || snap.digest.as_deref().is_some_and(|d| !valid_digest(d))
        || (!snap.members.is_empty() && snap.digest.is_none())
    {
        return None;
    }
    let mut referenced = std::collections::BTreeSet::new();
    for (passage, hash) in &snap.members {
        if passage.len() > 2048
            || ikigai_core::Iri::parse(passage).is_err()
            || !snap.embeddings.contains_key(hash)
        {
            return None;
        }
        referenced.insert(hash);
    }
    if referenced.len() != snap.embeddings.len() {
        return None;
    }
    for (hash, vector) in &snap.embeddings {
        if hash.len() != 64
            || !hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || vector.len() != snap.dimensions
        {
            return None;
        }
        let norm_squared: f64 = vector.iter().map(|&v| f64::from(v).powi(2)).sum();
        if !(0.99999..=1.00001).contains(&norm_squared) {
            return None;
        }
    }
    Some(State::Ready(Arc::new(snap)))
}

/// Bound the allocation during serialization too, not just before publishing the result.
struct Bounded(Vec<u8>);

impl Write for Bounded {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_STATE_BYTES - self.0.len() {
            return Err(io::Error::other("snapshot limit"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) type Cache = std::sync::Mutex<BTreeMap<String, (ContentId, State)>>;

pub(crate) async fn load(inv: &Invocation<'_>, cache: &Cache, n: &str) -> Result<Stored> {
    let target = iri(&format!("{STATE_PREFIX}{n}"))?;
    let repr = match inv.source(&target).await {
        Ok(repr) => repr,
        Err(Error::Unresolved(missing)) if missing == target => return Ok(Stored::Unmounted),
        Err(Error::Endpoint(detail)) if detail == "sub-requests require a kernel context" => {
            return Ok(Stored::Unmounted);
        }
        Err(Error::NotFound(_)) => return Ok(Stored::Missing),
        Err(e @ (Error::Denied(_) | Error::DepthExceeded { .. })) => return Err(e),
        Err(_) => return Err(unreadable(n)),
    };
    let id = repr.content_id();
    if repr.bytes.len() > MAX_STATE_BYTES {
        return Ok(Stored::File(id, State::Oversize));
    }
    if let Some((held, snapshot)) = cache.lock().expect("snapshot cache lock").get(n) {
        if held == &id {
            return Ok(Stored::File(id, snapshot.clone()));
        }
    }
    let snapshot = decode(n, &repr.bytes).unwrap_or(State::Corrupt);
    cache
        .lock()
        .expect("snapshot cache lock")
        .insert(n.to_string(), (id, snapshot.clone()));
    Ok(Stored::File(id, snapshot))
}

pub(crate) async fn save(
    inv: &Invocation<'_>,
    n: &str,
    stored: &Stored,
    snapshot: Option<&Snapshot>,
) -> Result<()> {
    let mut bytes = Bounded(VERSION.to_vec());
    bytes.0.resize(VERSION.len() + 65, b'\n');
    let start = bytes.0.len();
    serde_json::to_writer(&mut bytes, &snapshot).map_err(|_| too_large(n))?;
    let checksum = sha256_hex(&bytes.0[start..]);
    bytes.0[VERSION.len()..start - 1].copy_from_slice(checksum.as_bytes());
    let request = Request::new(Verb::Sink, iri(&format!("{STATE_PREFIX}{n}"))?)
        .with_arg("content", ArgRef::Inline(bytes.0));
    let request = match stored {
        Stored::File(id, _) => {
            request.with_arg("if-match", ArgRef::Inline(id.to_string().into_bytes()))
        }
        Stored::Missing => request.with_arg("if-none-match", ArgRef::Inline(b"*".to_vec())),
        Stored::Unmounted => unreachable!("save requires a state mount"),
    };
    match inv.issue(request).await {
        Ok(_) => Ok(()),
        Err(e @ (Error::Denied(_) | Error::Conflict(_) | Error::DepthExceeded { .. })) => Err(e),
        Err(_) => Err(Error::Endpoint(format!(
            "the stored state of index `{n}` could not be written; check its state mount"
        ))),
    }
}
