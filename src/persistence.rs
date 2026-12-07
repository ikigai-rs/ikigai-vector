//! The flat index's atomic member list points to separately stored embeddings.
//! Each embedding is partitioned by index, model digest and text hash.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::sync::{Arc, OnceLock};

use ikigai_core::{ArgRef, ContentId, Error, Invocation, Request, Result, Verb};
use serde::{Deserialize, Serialize};

use crate::index::rebuild_hint;
use crate::{
    iri, sha256_hex, Declaration, Flat, IndexState, FLAT, MAX_K_LIMIT, MODEL_DIGEST_PREFIX,
    STATE_PREFIX, STORED_EMBEDDING_PREFIX,
};

const VERSION: &[u8] = b"ikigai-vector-state 1\n";
/// The maximum conservative reservation for the active index and its encoded member list.
pub const MAX_STATE_BYTES: usize = 64 * 1024 * 1024;
/// Maximum encoded member-list size, small enough for a conditional file sink to reread it.
pub const MAX_MEMBER_LIST_BYTES: usize = 8 * 1024 * 1024;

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
    OversizeMembers,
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
            Self::File(_, State::OversizeMembers) => Err(member_list_too_large(n)),
            _ => Ok(None),
        }
    }
}

pub(crate) fn unreadable(n: &str) -> Error {
    Error::Endpoint(format!(
        "the stored state of index `{n}` cannot be read; {} to repair it",
        rebuild_hint(n)
    ))
}

fn unavailable(n: &str) -> Error {
    Error::Endpoint(format!("the stored state of index `{n}` is unavailable; repair its state mount, then {} to repair it", rebuild_hint(n)))
}

fn member_list_too_large(n: &str) -> Error {
    Error::Endpoint(format!("the member list of index `{n}` exceeds {MAX_MEMBER_LIST_BYTES} bytes; use fewer members, or {} to replace it", rebuild_hint(n)))
}

fn storage_full(n: &str) -> Error {
    Error::Endpoint(format!("the storage quota for index `{n}` was exceeded; remove unreferenced entries or enlarge its state mount"))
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
    #[serde(skip)]
    embeddings: BTreeMap<String, Arc<Vec<f32>>>,
    #[serde(skip)]
    dirty: BTreeSet<String>,
    /// The stored size of each entry read or written, by text hash: the room check counts these
    /// bytes, and reserves [`Snapshot::reservation`] only for an entry not yet read or written.
    #[serde(skip)]
    sizes: BTreeMap<String, usize>,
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
            dirty: BTreeSet::new(),
            sizes: BTreeMap::new(),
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

    /// The most bytes one stored entry of this index may take: what is reserved for an entry
    /// whose size is not known yet, and what a write past it is refused at.
    pub(crate) fn reservation(&self) -> usize {
        self.dimensions.saturating_mul(16).saturating_add(1024)
    }

    /// Count the stored bytes of each referenced entry (the reservation where not yet known) and
    /// of the member list, against [`MAX_STATE_BYTES`].
    pub(crate) fn check_room(&self, extra_member: Option<&str>) -> Result<()> {
        let can_replace_unique = extra_member
            .and_then(|name| self.members.get(name))
            .is_some_and(|old| self.members.values().filter(|hash| *hash == old).count() == 1);
        let distinct = self.members.values().collect::<BTreeSet<_>>().len()
            + usize::from(extra_member.is_some() && !can_replace_unique);
        let members_bytes: usize = self
            .members
            .keys()
            .map(|name| name.len() + 80)
            .sum::<usize>()
            + extra_member
                .filter(|name| !self.members.contains_key(*name))
                .map_or(0, |name| name.len() + 80);
        if members_bytes.saturating_add(4096) > MAX_MEMBER_LIST_BYTES {
            return Err(member_list_too_large(&self.index));
        }
        let reservation = self.reservation();
        let hashes = self.members.values().collect::<BTreeSet<_>>();
        let known: usize = hashes
            .iter()
            .map(|hash| self.sizes.get(*hash).copied().unwrap_or(reservation))
            .sum();
        // The extra member's entry is not written yet: reserve for it.
        let extra = distinct.saturating_sub(hashes.len());
        if known
            .saturating_add(extra.saturating_mul(reservation))
            .saturating_add(members_bytes)
            > MAX_STATE_BYTES
        {
            return Err(too_large(&self.index));
        }
        Ok(())
    }

    pub(crate) fn check_rebuild_room(&self, members: &[String]) -> Result<()> {
        let names = members.iter().map(|name| name.len() + 80).sum::<usize>();
        if names.saturating_add(4096) > MAX_MEMBER_LIST_BYTES {
            return Err(member_list_too_large(&self.index));
        }
        Ok(())
    }

    pub(crate) fn set_max_k(&mut self, max_k: u32) {
        self.max_k = max_k;
        self.flat = Arc::default();
    }

    pub(crate) fn insert(&mut self, passage: &str, hash: String, vector: Vec<f32>) -> Result<()> {
        self.flat = Arc::default();
        self.embeddings.insert(hash.clone(), Arc::new(vector));
        self.dirty.insert(hash.clone());
        if let Some(old) = self.members.insert(passage.to_string(), hash) {
            self.prune(&old);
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
            self.dirty.remove(hash);
            self.sizes.remove(hash);
        }
    }

    pub(crate) fn embedding(&self, hash: &str) -> Option<&[f32]> {
        self.embeddings.get(hash).map(|vector| vector.as_slice())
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

    pub(crate) async fn current_digest(&self, inv: &Invocation<'_>) -> Result<String> {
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
        if got.len() > 127 {
            return Err(Error::Endpoint(format!("the model digest of index `{n}` exceeds 127 bytes; use a shorter digest before rebuilding the index")));
        }
        if !valid_digest(got) {
            return Err(unavailable());
        }
        Ok(got.to_owned())
    }

    pub(crate) async fn check_against(&self, inv: &Invocation<'_>, held: &str) -> Result<()> {
        let n = &self.index;
        let got = self.current_digest(inv).await?;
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
    !value.is_empty() && value.len() <= 127 && value.bytes().all(|b| b.is_ascii_graphic())
}

fn valid_hash(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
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
    for (passage, hash) in &snap.members {
        if passage.len() > 2048 || ikigai_core::Iri::parse(passage).is_err() || !valid_hash(hash) {
            return None;
        }
    }
    if snap.check_room(None).is_err() {
        return None;
    }
    Some(State::Ready(Arc::new(snap)))
}

/// The digest is encoded as hexadecimal UTF-8 so each mount binding is a single IRI component.
fn embedding_target(n: &str, digest: &str, hash: &str) -> Result<ikigai_core::Iri> {
    let digest = digest
        .as_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    iri(&format!(
        "{STORED_EMBEDDING_PREFIX}{n}:digest:{digest}:hash:{hash}"
    ))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EmbeddingFile {
    index: String,
    digest: String,
    hash: String,
    vector: Vec<f32>,
}

const EMBEDDING_VERSION: &[u8] = b"ikigai-vector-embedding 1\n";

fn embedding_bytes(n: &str, digest: &str, hash: &str, vector: &[f32]) -> Result<Vec<u8>> {
    let entry = EmbeddingFile {
        index: n.to_owned(),
        digest: digest.to_owned(),
        hash: hash.to_owned(),
        vector: vector.to_vec(),
    };
    let body = serde_json::to_vec(&entry).map_err(|_| unreadable(n))?;
    let mut result = EMBEDDING_VERSION.to_vec();
    result.extend_from_slice(sha256_hex(&body).as_bytes());
    result.push(b'\n');
    result.extend_from_slice(&body);
    Ok(result)
}

fn read_embedding(
    n: &str,
    digest: &str,
    hash: &str,
    dimensions: usize,
    bytes: &[u8],
) -> Option<Vec<f32>> {
    if bytes.len() > dimensions.saturating_mul(16).saturating_add(1024) {
        return None;
    }
    let rest = bytes.strip_prefix(EMBEDDING_VERSION)?;
    let (checksum, body) = rest.split_at_checked(64)?;
    let body = body.strip_prefix(b"\n")?;
    if checksum != sha256_hex(body).as_bytes() {
        return None;
    }
    let entry: EmbeddingFile = serde_json::from_slice(body).ok()?;
    if entry.index != n
        || entry.digest != digest
        || entry.hash != hash
        || entry.vector.len() != dimensions
    {
        return None;
    }
    let norm: f64 = entry.vector.iter().map(|v| f64::from(*v).powi(2)).sum();
    if !(0.99999..=1.00001).contains(&norm) {
        return None;
    }
    Some(entry.vector)
}

/// Load embeddings only after the caller has checked the current model digest.
pub(crate) async fn hydrate(inv: &Invocation<'_>, snapshot: &mut Snapshot) -> Result<()> {
    if hydrate_or_missing(inv, snapshot).await? {
        Ok(())
    } else {
        Err(unreadable(&snapshot.index))
    }
}

/// [`hydrate`], answering `false` when a listed entry is not found: a writer may have published
/// a newer member list and collected that entry since this one was read, so the caller re-reads
/// the member list once before calling it unreadable.
pub(crate) async fn hydrate_or_missing(
    inv: &Invocation<'_>,
    snapshot: &mut Snapshot,
) -> Result<bool> {
    let Some(digest) = snapshot.digest.as_deref() else {
        return Ok(true);
    };
    for hash in snapshot.members.values().collect::<BTreeSet<_>>() {
        if snapshot.embeddings.contains_key(hash) {
            continue;
        }
        let target = embedding_target(&snapshot.index, digest, hash)?;
        let repr = match inv.source(&target).await {
            Ok(repr) => repr,
            Err(Error::NotFound(_)) => return Ok(false),
            Err(e @ (Error::Denied(_) | Error::DepthExceeded { .. })) => return Err(e),
            Err(_) => return Err(unavailable(&snapshot.index)),
        };
        let vector = read_embedding(
            &snapshot.index,
            digest,
            hash,
            snapshot.dimensions,
            &repr.bytes,
        )
        .ok_or_else(|| unreadable(&snapshot.index))?;
        snapshot.sizes.insert(hash.clone(), repr.bytes.len());
        snapshot.embeddings.insert(hash.clone(), Arc::new(vector));
    }
    Ok(true)
}

/// The stored entries a member list names: (model digest, text hash).
fn entries(snapshot: Option<&Snapshot>) -> BTreeSet<(String, String)> {
    snapshot
        .and_then(|s| s.digest.as_ref().map(|d| (d, &s.members)))
        .map(|(digest, members)| {
            members
                .values()
                .map(|hash| (digest.clone(), hash.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// After a member list is published, delete the entries the previous one named and this one
/// does not. A reader still holding the previous list re-reads it once when an entry it names
/// is gone. A failed delete leaves an unreferenced entry, which a later add may reuse.
/// The current list is checked again before each delete, but a concurrent publication can
/// still occur between that check and the delete; the mount does not make them atomic.
async fn collect(inv: &Invocation<'_>, n: &str, before: &Stored, after: Option<&Snapshot>) {
    let Stored::File(_, State::Ready(old)) = before else {
        return;
    };
    let kept = entries(after);
    for (digest, hash) in entries(Some(old)).difference(&kept) {
        // Another writer may have published a list that uses this entry since our sink.
        // Refuse to collect when the current list cannot be inspected.
        let Ok(target) = iri(&format!("{STATE_PREFIX}{n}")) else {
            continue;
        };
        let Ok(current) = inv.source(&target).await else {
            continue;
        };
        match decode(n, &current.bytes) {
            Some(State::Ready(current))
                if !entries(Some(&current)).contains(&(digest.clone(), hash.clone())) => {}
            Some(State::Retired) => {}
            _ => continue,
        }
        if let Ok(target) = embedding_target(n, digest, hash) {
            let _ = inv.issue(Request::new(Verb::Delete, target)).await;
        }
    }
}

async fn save_embeddings(
    inv: &Invocation<'_>,
    snapshot: &mut Snapshot,
    repair: bool,
) -> Result<()> {
    let Some(digest) = snapshot.digest.as_deref() else {
        return Ok(());
    };
    for hash in snapshot.dirty.clone() {
        let vector = snapshot
            .embeddings
            .get(&hash)
            .ok_or_else(|| unreadable(&snapshot.index))?;
        let bytes = embedding_bytes(&snapshot.index, digest, &hash, vector)?;
        if bytes.len() > snapshot.reservation() {
            return Err(too_large(&snapshot.index));
        }
        snapshot.sizes.insert(hash.clone(), bytes.len());
        let target = embedding_target(&snapshot.index, digest, &hash)?;
        let request = Request::new(Verb::Sink, target.clone())
            .with_arg("content", ArgRef::Inline(bytes.clone()))
            .with_arg("if-none-match", ArgRef::Inline(b"*".to_vec()));
        match inv.issue(request).await {
            Ok(_) => (),
            Err(Error::Conflict(_)) => {
                let existing = inv
                    .source(&target)
                    .await
                    .map_err(|_| unreadable(&snapshot.index))?;
                if existing.bytes != bytes {
                    if !repair {
                        let vector = read_embedding(
                            &snapshot.index,
                            digest,
                            &hash,
                            snapshot.dimensions,
                            &existing.bytes,
                        )
                        .ok_or_else(|| unreadable(&snapshot.index))?;
                        snapshot.sizes.insert(hash.clone(), existing.bytes.len());
                        snapshot.embeddings.insert(hash.clone(), Arc::new(vector));
                        snapshot.flat = Arc::default();
                        continue;
                    }
                    let replacement = Request::new(Verb::Sink, target.clone())
                        .with_arg("content", ArgRef::Inline(bytes))
                        .with_arg(
                            "if-match",
                            ArgRef::Inline(existing.content_id().to_string().into_bytes()),
                        );
                    inv.issue(replacement).await?;
                }
            }
            Err(e @ (Error::Denied(_) | Error::DepthExceeded { .. })) => return Err(e),
            Err(Error::OverBudget { .. }) => return Err(storage_full(&snapshot.index)),
            Err(_) => {
                return Err(Error::Endpoint(format!(
                    "the stored state of index `{}` could not be written; check its state mount",
                    snapshot.index
                )))
            }
        }
    }
    Ok(())
}

/// Bound the allocation during serialization too, not just before publishing the result.
struct Bounded(Vec<u8>);

impl Write for Bounded {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_MEMBER_LIST_BYTES - self.0.len() {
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
        Err(_) => return Err(unavailable(n)),
    };
    let id = repr.content_id();
    if repr.bytes.len() > MAX_STATE_BYTES {
        return Ok(Stored::File(id, State::Oversize));
    }
    if repr.bytes.len() > MAX_MEMBER_LIST_BYTES {
        return Ok(Stored::File(id, State::OversizeMembers));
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
    mut snapshot: Option<&mut Snapshot>,
    cache: Option<&Cache>,
    repair: bool,
) -> Result<()> {
    if let Some(snapshot) = snapshot.as_deref_mut() {
        save_embeddings(inv, snapshot, repair).await?;
    }
    let mut bytes = Bounded(VERSION.to_vec());
    bytes.0.resize(VERSION.len() + 65, b'\n');
    let start = bytes.0.len();
    serde_json::to_writer(&mut bytes, &snapshot.as_deref())
        .map_err(|_| member_list_too_large(n))?;
    let checksum = sha256_hex(&bytes.0[start..]);
    bytes.0[VERSION.len()..start - 1].copy_from_slice(checksum.as_bytes());
    let request = Request::new(Verb::Sink, iri(&format!("{STATE_PREFIX}{n}"))?)
        .with_arg("content", ArgRef::Inline(bytes.0.clone()));
    let request = match stored {
        Stored::File(id, _) => {
            request.with_arg("if-match", ArgRef::Inline(id.to_string().into_bytes()))
        }
        Stored::Missing => request.with_arg("if-none-match", ArgRef::Inline(b"*".to_vec())),
        Stored::Unmounted => unreachable!("save requires a state mount"),
    };
    let content_id =
        ikigai_core::Representation::new(ikigai_core::ReprType::new("text/plain"), bytes.0.clone())
            .content_id();
    match inv.issue(request).await {
        Ok(_) => {
            collect(inv, n, stored, snapshot.as_deref()).await;
            if let (Some(cache), Some(snapshot)) = (cache, snapshot) {
                let mut snapshot = snapshot.clone();
                snapshot.dirty.clear();
                cache
                    .lock()
                    .expect("snapshot cache lock")
                    .insert(n.to_owned(), (content_id, State::Ready(Arc::new(snapshot))));
            }
            Ok(())
        }
        Err(e @ (Error::Denied(_) | Error::Conflict(_) | Error::DepthExceeded { .. })) => Err(e),
        Err(Error::OverBudget { .. }) => Err(storage_full(n)),
        Err(_) => Err(Error::Endpoint(format!(
            "the stored state of index `{n}` could not be written; check its state mount"
        ))),
    }
}
