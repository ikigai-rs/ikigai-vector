//! The flat index's atomic member list points to separately stored embeddings.
//! Each embedding is partitioned by index, model digest and text hash.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::sync::{Arc, OnceLock};

use ikigai_core::{ArgRef, ContentId, Error, Invocation, Representation, Request, Result, Verb};
use serde::{Deserialize, Serialize};

use crate::index::rebuild_hint;
use crate::{
    iri, sha256_hex, Declaration, Flat, IndexState, FLAT, MAX_K_LIMIT, MODEL_DIGEST_PREFIX,
    STATE_PREFIX, STORED_EMBEDDING_PREFIX,
};

const VERSION: &[u8] = b"ikigai-vector-state 1\n";
/// Maximum encoded bytes for a member list and the distinct entries it references.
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
    UnsupportedVersion(u32),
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
            Self::File(_, State::UnsupportedVersion(version)) => {
                Err(unsupported(n, "member list", *version))
            }
            _ => Ok(None),
        }
    }
}

fn unsupported(n: &str, file: &str, version: u32) -> Error {
    Error::Endpoint(format!(
        "the {file} of index `{n}` uses unsupported format version {version}; only version 1 is supported; {} to replace it",
        rebuild_hint(n)
    ))
}

fn unsupported_version(bytes: &[u8], prefix: &[u8]) -> Option<u32> {
    let end = bytes.iter().position(|&byte| byte == b'\n')?;
    let digits = bytes[..end].strip_prefix(prefix)?;
    if !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(digits).ok()?.parse().ok()
}

pub(crate) fn unreadable(n: &str) -> Error {
    Error::Endpoint(format!(
        "the stored state of index `{n}` cannot be read; {} to repair it",
        rebuild_hint(n)
    ))
}

pub(crate) fn retry_read(n: &str) -> Error {
    Error::Conflict(format!(
        "the stored state of index `{n}` changed while it was being read; retry the request"
    ))
}

fn retryable_read(error: &Error) -> bool {
    // ikigai-fs returns typed Conflict during streaming, but 0.7.0 src/lib.rs:2720
    // uses an untyped Endpoint error when the path changes during the filesystem walk.
    matches!(error, Error::Conflict(_) | Error::Unavailable(_))
        || matches!(error, Error::Endpoint(why) if why.ends_with(" changed on disk while the request was being served; retry"))
}

fn unavailable(n: &str) -> Error {
    Error::Endpoint(format!("the stored state of index `{n}` is unavailable; repair its state mount, then {} to repair it", rebuild_hint(n)))
}

fn read_budget(n: &str) -> Error {
    Error::OverBudget {
        detail: format!(
            "the run's byte budget stopped the read of stored state for index `{n}`; ask again"
        ),
    }
}

pub(crate) fn missing_entry(n: &str, hash: &str) -> Error {
    Error::Endpoint(format!(
        "the stored state of index `{n}` cannot be read because stored embedding `{hash}` is missing; {} to repair it",
        rebuild_hint(n)
    ))
}

fn member_list_too_large(n: &str) -> Error {
    Error::Endpoint(format!("the member list of index `{n}` exceeds {MAX_MEMBER_LIST_BYTES} bytes; use fewer members, or {} to replace it", rebuild_hint(n)))
}

fn storage_full(n: &str) -> Error {
    Error::Endpoint(format!("the storage quota for index `{n}` was exceeded; enlarge its state mount or use fewer members or lower-dimensional embeddings"))
}

fn write_error(n: &str, error: Error) -> Error {
    match error {
        e @ (Error::Denied(_) | Error::DepthExceeded { .. }) => e,
        Error::OverBudget { .. } => storage_full(n),
        Error::Conflict(_) => Error::Conflict(format!(
            "the stored state of index `{n}` changed before the write was published; sink it again"
        )),
        Error::Unavailable(_) => Error::Unavailable(format!(
            "the state or stored-embedding mount of index `{n}` is temporarily unavailable; retry the write"
        )),
        _ => Error::Endpoint(format!(
            "the stored state of index `{n}` could not be written; restore write access to its state and stored-embedding mounts, then retry the write"
        )),
    }
}

/// Ask the mount to admit a conditional Sink on the exact target. No content is
/// supplied: even a mount that ignores the condition must not have bytes to write.
async fn check_sink(inv: &Invocation<'_>, n: &str, target: ikigai_core::Iri) -> Result<()> {
    let token = Representation::new(
        ikigai_core::ReprType::new("application/octet-stream"),
        Vec::new(),
    )
    .content_id();
    let request = Request::new(Verb::Sink, target)
        .with_arg("if-match", ArgRef::Inline(token.to_string().into_bytes()));
    match inv.issue(request).await {
        Err(Error::MissingArgument(name)) if name == "content" => Ok(()),
        Err(Error::Conflict(_) | Error::NotFound(_)) => Ok(()),
        Err(error) => Err(write_error(n, error)),
        // A mount must reject a missing body, not treat it as empty content.
        Ok(_) => Err(write_error(n, Error::MissingArgument("content".into()))),
    }
}

pub(crate) async fn check_state_sink(inv: &Invocation<'_>, n: &str) -> Result<()> {
    check_sink(inv, n, iri(&format!("{STATE_PREFIX}{n}"))?).await
}

pub(crate) async fn check_entry_sink(
    inv: &Invocation<'_>,
    n: &str,
    digest: &str,
    hash: &str,
) -> Result<()> {
    check_sink(inv, n, embedding_target(n, digest, hash)?).await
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
    /// The encoded size of each entry, by text hash. Reads, rebuild preparation and writes
    /// record the size. The room check uses [`Snapshot::reservation`] for an unknown size.
    #[serde(skip)]
    sizes: BTreeMap<String, usize>,
    #[serde(skip)]
    flat: Arc<OnceLock<IndexState>>,
    #[serde(skip)]
    list_bytes: usize,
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
            list_bytes: 0,
        }
    }

    /// Carry validated entries across a list retry, not across an embedding identity change.
    pub(crate) fn reuse_hydrated(&mut self, prior: &Self) {
        if self.index != prior.index
            || self.digest != prior.digest
            || self.dimensions != prior.dimensions
        {
            return;
        }
        for hash in self.members.values().collect::<BTreeSet<_>>() {
            if let Some((vector, size)) = prior.embeddings.get(hash).zip(prior.sizes.get(hash)) {
                self.embeddings
                    .entry(hash.clone())
                    .or_insert_with(|| vector.clone());
                self.sizes.entry(hash.clone()).or_insert(*size);
            }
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
    pub(crate) fn check_room(&self, update: Option<(&str, &str)>) -> Result<()> {
        let members_bytes: usize = self
            .members
            .keys()
            .map(|name| name.len() + 80)
            .sum::<usize>()
            + update
                .filter(|(name, _)| !self.members.contains_key(*name))
                .map_or(0, |(name, _)| name.len() + 80);
        let list_bytes = members_bytes.saturating_add(4096);
        if list_bytes > MAX_MEMBER_LIST_BYTES {
            return Err(member_list_too_large(&self.index));
        }

        // Refreshing a member charges the new hash. The previous hash still counts
        // if another member names it, and a reused hash is charged only once.
        let hashes: BTreeSet<_> = self
            .members
            .iter()
            .filter(|(name, _)| update.is_none_or(|(changed, _)| name.as_str() != changed))
            .map(|(_, hash)| hash.as_str())
            .chain(update.map(|(_, hash)| hash))
            .collect();
        let reservation = self.reservation();
        let total = hashes.iter().fold(list_bytes, |bytes, hash| {
            bytes.saturating_add(self.sizes.get(*hash).copied().unwrap_or(reservation))
        });
        if total > MAX_STATE_BYTES {
            return Err(too_large(&self.index));
        }
        Ok(())
    }

    fn check_stored_size(&self, list_bytes: usize) -> Result<()> {
        if self
            .sizes
            .values()
            .copied()
            .sum::<usize>()
            .saturating_add(list_bytes)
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

    pub(crate) fn check_rebuild_minimum_size(&self, distinct: usize) -> Result<()> {
        // Each number needs at least one byte and all but the first need a comma,
        // even without the list, entry headers and JSON object fields.
        let vector_minimum = self.dimensions.saturating_mul(2).saturating_sub(1);
        if distinct.saturating_mul(vector_minimum) > MAX_STATE_BYTES {
            return Err(too_large(&self.index));
        }
        Ok(())
    }

    /// A rebuilt vector is already available, so charge its encoded size, not the reserve.
    pub(crate) fn insert_rebuilt(
        &mut self,
        passage: &str,
        digest: &str,
        hash: String,
        vector: Vec<f32>,
    ) -> Result<()> {
        let bytes = embedding_bytes(&self.index, digest, &hash, &vector)?.len();
        if bytes > self.reservation() {
            return Err(too_large(&self.index));
        }
        self.sizes.insert(hash.clone(), bytes);
        self.insert(passage, hash, vector)?;
        self.check_room(None)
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
            crate::declaration::check_model(provider).map_err(|_| Error::Endpoint(format!(
                "the provider of index `{n}` is not a valid name; fix the declaration before rebuilding the index"
            )))?;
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
            Err(Error::OverBudget { .. }) => return Err(read_budget(n)),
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
    let Some(rest) = bytes.strip_prefix(VERSION) else {
        return unsupported_version(bytes, b"ikigai-vector-state ").map(State::UnsupportedVersion);
    };
    let (checksum, body) = rest.split_at_checked(64)?;
    let body = body.strip_prefix(b"\n")?;
    if checksum != sha256_hex(body).as_bytes() {
        return None;
    }
    let Some(mut snap) = serde_json::from_slice::<Option<Snapshot>>(body).ok()? else {
        return Some(State::Retired);
    };
    if snap.index != n
        || crate::declaration::check_model(&snap.model).is_err()
        || snap
            .provider
            .as_deref()
            .is_some_and(|p| crate::declaration::check_model(p).is_err())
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
    snap.list_bytes = bytes.len();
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
) -> Result<Vec<f32>> {
    let bad = || unreadable(n);
    if bytes.len() > dimensions.saturating_mul(16).saturating_add(1024) {
        return Err(bad());
    }
    let Some(rest) = bytes.strip_prefix(EMBEDDING_VERSION) else {
        return Err(
            match unsupported_version(bytes, b"ikigai-vector-embedding ") {
                Some(version) => unsupported(n, "stored embedding", version),
                None => bad(),
            },
        );
    };
    let (checksum, body) = rest.split_at_checked(64).ok_or_else(bad)?;
    let body = body.strip_prefix(b"\n").ok_or_else(bad)?;
    if checksum != sha256_hex(body).as_bytes() {
        return Err(bad());
    }
    let entry: EmbeddingFile = serde_json::from_slice(body).map_err(|_| bad())?;
    if entry.index != n
        || entry.digest != digest
        || entry.hash != hash
        || entry.vector.len() != dimensions
    {
        return Err(bad());
    }
    let norm: f64 = entry.vector.iter().map(|v| f64::from(*v).powi(2)).sum();
    if !(0.99999..=1.00001).contains(&norm) {
        return Err(bad());
    }
    Ok(entry.vector)
}

/// Load embeddings only after the caller has checked the current model digest.
pub(crate) async fn hydrate(inv: &Invocation<'_>, snapshot: &mut Snapshot) -> Result<()> {
    match hydrate_entries(inv, snapshot, false).await? {
        Hydration::Complete => Ok(()),
        Hydration::Missing(hash) => Err(missing_entry(&snapshot.index, &hash)),
        Hydration::Retry => Err(retry_read(&snapshot.index)),
    }
}

pub(crate) enum Hydration {
    Complete,
    Missing(String),
    Retry,
}

/// A writer may have replaced an entry or collected it after this list was read.
pub(crate) async fn hydrate_or_missing(
    inv: &Invocation<'_>,
    snapshot: &mut Snapshot,
) -> Result<Hydration> {
    hydrate_entries(inv, snapshot, true).await
}

/// On the read path, hold a window of one encoded entry. Only the decoded, size-checked
/// vector survives. Charging all raw bytes permanently would leave no room for a second
/// member list near the state size limit, even if every surviving vector were reused.
async fn entry_window(
    inv: &Invocation<'_>,
    target: &ikigai_core::Iri,
    limit: usize,
) -> Result<Option<EntryWindow>> {
    let body = inv.source_body(target).await?.bytes;
    if body.len_hint().is_some_and(|len| len > limit as u64) {
        return Ok(None);
    }
    if let Some(bytes) = body.as_bytes() {
        return Ok(Some(EntryWindow {
            bytes: bytes.clone(),
            _held: None,
        }));
    }
    let mut stream = body.into_stream();
    let mut bytes = Vec::new();
    let mut held = inv
        .memory_budget()
        .map(|budget| budget.reserve(0))
        .transpose()?;
    while let Some(chunk) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
        let chunk = chunk?;
        if chunk.len() > limit - bytes.len() {
            return Ok(None);
        }
        if let Some(held) = &mut held {
            held.try_grow(chunk.len() as u64)?;
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Some(EntryWindow {
        bytes: bytes.into(),
        _held: held,
    }))
}

struct EntryWindow {
    bytes: ikigai_core::Bytes,
    _held: Option<ikigai_core::Reservation>,
}

async fn hydrate_entries(
    inv: &Invocation<'_>,
    snapshot: &mut Snapshot,
    windowed: bool,
) -> Result<Hydration> {
    let Some(digest) = snapshot.digest.as_deref() else {
        return Ok(Hydration::Complete);
    };
    let mut total = snapshot.sizes.values().copied().sum::<usize>() + snapshot.list_bytes;
    if total > MAX_STATE_BYTES {
        return Err(too_large(&snapshot.index));
    }
    for hash in snapshot.members.values().collect::<BTreeSet<_>>() {
        if snapshot.embeddings.contains_key(hash) {
            continue;
        }
        let target = embedding_target(&snapshot.index, digest, hash)?;
        let answer = if windowed {
            entry_window(inv, &target, snapshot.reservation()).await
        } else {
            inv.source(&target).await.map(|repr| {
                Some(EntryWindow {
                    bytes: repr.bytes.into(),
                    _held: None,
                })
            })
        };
        let entry = match answer {
            Ok(Some(entry)) => entry,
            Ok(None) => return Err(unreadable(&snapshot.index)),
            Err(Error::NotFound(_)) => return Ok(Hydration::Missing(hash.clone())),
            Err(e) if retryable_read(&e) => return Ok(Hydration::Retry),
            Err(e @ (Error::Denied(_) | Error::DepthExceeded { .. })) => return Err(e),
            Err(Error::OverBudget { .. }) => return Err(read_budget(&snapshot.index)),
            Err(_) => return Err(unavailable(&snapshot.index)),
        };
        let vector = read_embedding(
            &snapshot.index,
            digest,
            hash,
            snapshot.dimensions,
            &entry.bytes,
        )?;
        total = total.saturating_add(entry.bytes.len());
        if total > MAX_STATE_BYTES {
            return Err(too_large(&snapshot.index));
        }
        snapshot.sizes.insert(hash.clone(), entry.bytes.len());
        snapshot.embeddings.insert(hash.clone(), Arc::new(vector));
    }
    Ok(Hydration::Complete)
}

/// The stored entries a member list names: (model digest, text hash).
type EntryNames = BTreeSet<(String, String)>;

// Per index and instance; excess unreferenced entries are left on the mount.
const MAX_COLLECTION_RETRIES: usize = 32;

fn entries(snapshot: Option<&Snapshot>) -> EntryNames {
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

/// Share one fresh member-list observation across the batch. Never delete any entry
/// named by that observation. A publisher can still race this batch after the read.
async fn collect(
    inv: &Invocation<'_>,
    n: &str,
    candidates: EntryNames,
    published: EntryNames,
) -> EntryNames {
    if candidates.is_empty() {
        return candidates;
    }
    // A restart may have spent the run budget hydrating entries. The successfully
    // published list is already available without another charged read.
    let use_published = inv
        .memory_budget()
        .is_some_and(|budget| budget.remaining() < MAX_MEMBER_LIST_BYTES as u64);
    let named = if use_published {
        Some(published)
    } else {
        async {
            let list = iri(&format!("{STATE_PREFIX}{n}")).ok()?;
            let current = inv
                .with_memory_limit(MAX_MEMBER_LIST_BYTES as u64)
                .with_retries(0)
                .source(&list)
                .await
                .ok()?;
            if current.bytes.len() > MAX_MEMBER_LIST_BYTES {
                return None;
            }
            match decode(n, &current.bytes)? {
                State::Ready(snapshot) => Some(entries(Some(&snapshot))),
                State::Retired => Some(EntryNames::new()),
                _ => None,
            }
        }
        .await
    };
    let Some(named) = named else {
        return candidates;
    };
    let mut failed = EntryNames::new();
    for entry in candidates {
        if named.contains(&entry) {
            continue;
        }
        let result = match embedding_target(n, &entry.0, &entry.1) {
            Ok(target) => inv.issue(Request::new(Verb::Delete, target)).await,
            Err(error) => Err(error),
        };
        if !matches!(result, Ok(_) | Err(Error::NotFound(_))) {
            failed.insert(entry);
        }
    }
    failed
}

async fn save_embeddings(
    inv: &Invocation<'_>,
    snapshot: &mut Snapshot,
    repair: bool,
    before: &Stored,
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
                let existing = inv.source(&target).await.map_err(|error| match error {
                    e @ (Error::Denied(_) | Error::DepthExceeded { .. }) => e,
                    e if retryable_read(&e) || matches!(e, Error::NotFound(_)) => {
                        retry_read(&snapshot.index)
                    }
                    _ => unavailable(&snapshot.index),
                })?;
                if existing.bytes != bytes {
                    if !repair {
                        let decoded = read_embedding(
                            &snapshot.index,
                            digest,
                            &hash,
                            snapshot.dimensions,
                            &existing.bytes,
                        );
                        match decoded {
                            Ok(vector) => {
                                snapshot.sizes.insert(hash.clone(), existing.bytes.len());
                                snapshot.embeddings.insert(hash.clone(), Arc::new(vector));
                                snapshot.flat = Arc::default();
                                continue;
                            }
                            Err(error)
                                if matches!(before, Stored::File(_, State::Ready(prior))
                                if prior.digest.as_deref() == Some(digest)
                                    && prior.members.values().any(|named| named == &hash)) =>
                            {
                                return Err(error)
                            }
                            Err(_) => {} // The broken entry is not named by the list.
                        }
                    }
                    let replacement = Request::new(Verb::Sink, target.clone())
                        .with_arg("content", ArgRef::Inline(bytes))
                        .with_arg(
                            "if-match",
                            ArgRef::Inline(existing.content_id().to_string().into_bytes()),
                        );
                    inv.issue(replacement)
                        .await
                        .map_err(|error| write_error(&snapshot.index, error))?;
                }
            }
            Err(error) => return Err(write_error(&snapshot.index, error)),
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

pub(crate) enum CacheKey {
    Read(ContentId),
    // A sink need not return a representation of the file. Compare what the next Source
    // returns with the exact bytes published, then use the mount's content ID thereafter.
    Published(Vec<u8>),
}

#[derive(Default)]
pub(crate) struct Cache {
    pub(crate) lists: std::sync::Mutex<BTreeMap<String, (CacheKey, State)>>,
    // Keep retries independent from the decoded-list cache, which any read may replace.
    collection_retries: std::sync::Mutex<BTreeMap<String, EntryNames>>,
}

pub(crate) async fn load(inv: &Invocation<'_>, cache: &Cache, n: &str) -> Result<Stored> {
    let target = iri(&format!("{STATE_PREFIX}{n}"))?;
    let repr = match inv.source(&target).await {
        Err(e) if retryable_read(&e) => inv.source(&target).await,
        answer => answer,
    };
    let repr = match repr {
        Ok(repr) => repr,
        Err(Error::Unresolved(missing)) if missing == target => return Ok(Stored::Unmounted),
        Err(Error::Endpoint(detail)) if detail == "sub-requests require a kernel context" => {
            return Ok(Stored::Unmounted);
        }
        Err(Error::NotFound(_)) => return Ok(Stored::Missing),
        Err(e @ (Error::Denied(_) | Error::DepthExceeded { .. })) => return Err(e),
        Err(e) if retryable_read(&e) => return Err(retry_read(n)),
        Err(Error::OverBudget { .. }) => return Err(read_budget(n)),
        Err(_) => return Err(unavailable(n)),
    };
    let id = repr.content_id();
    if repr.bytes.len() > MAX_STATE_BYTES {
        return Ok(Stored::File(id, State::Oversize));
    }
    if repr.bytes.len() > MAX_MEMBER_LIST_BYTES {
        return Ok(Stored::File(id, State::OversizeMembers));
    }
    if let Some((held, snapshot)) = cache.lists.lock().expect("snapshot cache lock").get_mut(n) {
        let matches = match held {
            CacheKey::Read(held) => *held == id,
            CacheKey::Published(bytes) => bytes == &repr.bytes,
        };
        if matches {
            *held = CacheKey::Read(id);
            return Ok(Stored::File(id, snapshot.clone()));
        }
    }
    let snapshot = decode(n, &repr.bytes).unwrap_or(State::Corrupt);
    cache
        .lists
        .lock()
        .expect("snapshot cache lock")
        .insert(n.to_string(), (CacheKey::Read(id), snapshot.clone()));
    Ok(Stored::File(id, snapshot))
}

#[derive(Debug, Default)]
pub(crate) struct CollectionOutcome {
    pub(crate) waiting: usize,
    pub(crate) overflowed: bool,
}

pub(crate) async fn save(
    inv: &Invocation<'_>,
    n: &str,
    stored: &Stored,
    mut snapshot: Option<&mut Snapshot>,
    cache: Option<&Cache>,
    repair: bool,
) -> Result<CollectionOutcome> {
    let mut bytes = Bounded(VERSION.to_vec());
    bytes.0.resize(VERSION.len() + 65, b'\n');
    let start = bytes.0.len();
    serde_json::to_writer(&mut bytes, &snapshot.as_deref())
        .map_err(|_| member_list_too_large(n))?;
    let checksum = sha256_hex(&bytes.0[start..]);
    bytes.0[VERSION.len()..start - 1].copy_from_slice(checksum.as_bytes());
    if let Some(snapshot) = snapshot.as_deref_mut() {
        save_embeddings(inv, snapshot, repair, stored).await?;
        snapshot.check_stored_size(bytes.0.len())?;
        snapshot.list_bytes = bytes.0.len();
    }
    let request = Request::new(Verb::Sink, iri(&format!("{STATE_PREFIX}{n}"))?)
        .with_arg("content", ArgRef::Inline(bytes.0.clone()));
    let request = match stored {
        Stored::File(id, _) => {
            request.with_arg("if-match", ArgRef::Inline(id.to_string().into_bytes()))
        }
        Stored::Missing => request.with_arg("if-none-match", ArgRef::Inline(b"*".to_vec())),
        Stored::Unmounted => unreachable!("save requires a state mount"),
    };
    match inv.issue(request).await {
        Ok(_) => {
            let mut candidates = cache
                .and_then(|cache| {
                    cache
                        .collection_retries
                        .lock()
                        .expect("collection retry lock")
                        .remove(n)
                })
                .unwrap_or_default();
            if let Stored::File(_, State::Ready(old)) = stored {
                candidates.extend(
                    entries(Some(old))
                        .difference(&entries(snapshot.as_deref()))
                        .cloned(),
                );
            }
            let mut failed = collect(inv, n, candidates, entries(snapshot.as_deref())).await;
            let overflowed = failed.len() > MAX_COLLECTION_RETRIES;
            // Keep the first 32 names in (digest, hash) order, regardless of arrival order.
            while failed.len() > MAX_COLLECTION_RETRIES {
                failed.pop_last();
            }
            let waiting = failed.len();
            if let Some(cache) = cache {
                if !failed.is_empty() {
                    cache
                        .collection_retries
                        .lock()
                        .expect("collection retry lock")
                        .entry(n.to_owned())
                        .or_default()
                        .extend(failed);
                }
                let state = if let Some(snapshot) = snapshot {
                    let mut snapshot = snapshot.clone();
                    snapshot.dirty.clear();
                    State::Ready(Arc::new(snapshot))
                } else {
                    State::Retired
                };
                cache
                    .lists
                    .lock()
                    .expect("snapshot cache lock")
                    .insert(n.to_owned(), (CacheKey::Published(bytes.0), state));
            }
            Ok(CollectionOutcome {
                waiting,
                overflowed,
            })
        }
        Err(error) => Err(write_error(n, error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn small_snapshot() -> Snapshot {
        Snapshot::empty(
            &Declaration::parse(
                "a",
                br#"@prefix v: <https://ikigai-rs.dev/ns/vector#> .
            <> v:model "m"; v:dimensions 1."#,
            )
            .unwrap(),
        )
    }

    fn long_names() -> Vec<String> {
        (0..4000)
            .map(|i| format!("urn:example:{i:04}:{}", "x".repeat(2031)))
            .collect()
    }

    #[test]
    fn the_member_list_cap_is_enforced_before_add_and_rebuild() {
        let mut snapshot = small_snapshot();
        let names = long_names();
        let hash = "0".repeat(64);
        for name in &names[..3999] {
            snapshot.members.insert(name.clone(), hash.clone());
        }
        assert!(snapshot
            .check_room(Some((&names[3999], &hash)))
            .unwrap_err()
            .to_string()
            .contains("member list of index `a`"));
        assert!(snapshot
            .check_rebuild_room(&names)
            .unwrap_err()
            .to_string()
            .contains("member list of index `a`"));
    }

    #[test]
    fn the_writer_bounds_its_encoded_member_list() {
        let mut snapshot = small_snapshot();
        let hash = "0".repeat(64);
        for name in long_names() {
            snapshot.members.insert(name, hash.clone());
        }
        let request = Request::new(Verb::Sink, iri("urn:vector:index:name:a").unwrap());
        let bindings = ikigai_core::Bindings::default();
        let cap = ikigai_core::Capability::root();
        let inv = Invocation::detached(&request, &bindings, &cap);
        let error = futures::executor::block_on(save(
            &inv,
            "a",
            &Stored::Missing,
            Some(&mut snapshot),
            None,
            false,
        ))
        .unwrap_err();
        assert!(
            error.to_string().contains("member list of index `a`"),
            "{error}"
        );
    }

    #[test]
    fn the_entry_writer_refuses_an_oversized_vector_before_sinking() {
        let mut snapshot = small_snapshot();
        snapshot.digest = Some("digest".into());
        snapshot
            .insert("urn:example:p", "0".repeat(64), vec![0.1; 1024])
            .unwrap();
        let request = Request::new(Verb::Sink, iri("urn:vector:index:name:a").unwrap());
        let bindings = ikigai_core::Bindings::default();
        let cap = ikigai_core::Capability::root();
        let inv = Invocation::detached(&request, &bindings, &cap);
        let error = futures::executor::block_on(save_embeddings(
            &inv,
            &mut snapshot,
            false,
            &Stored::Missing,
        ))
        .unwrap_err();
        assert!(
            error.to_string().contains("exceeds 67108864 bytes"),
            "{error}"
        );
    }

    #[test]
    fn rebuilt_entries_record_their_exact_encoded_size() {
        let mut snapshot = small_snapshot();
        let hash = "0".repeat(64);
        let vector = vec![1.0];
        let expected = embedding_bytes("a", "digest", &hash, &vector)
            .unwrap()
            .len();
        snapshot
            .insert_rebuilt("urn:example:new", "digest", hash.clone(), vector)
            .unwrap();
        assert_eq!(snapshot.sizes.get(&hash), Some(&expected));
    }

    #[test]
    fn rebuild_refuses_an_oversized_entry_before_inserting_it() {
        let mut snapshot = small_snapshot();
        let error = snapshot
            .insert_rebuilt("urn:example:new", "digest", "0".repeat(64), vec![0.1; 1024])
            .unwrap_err();
        assert!(
            error.to_string().contains("exceeds 67108864 bytes"),
            "{error}"
        );
        assert!(snapshot.members.is_empty());
    }

    struct ExistingEntry(Representation);

    #[async_trait::async_trait]
    impl ikigai_core::Issuer for ExistingEntry {
        async fn issue(
            &self,
            request: Request,
            _: &ikigai_core::Capability,
        ) -> Result<Representation> {
            assert!(request.target.as_str().starts_with(STORED_EMBEDDING_PREFIX));
            match request.verb {
                Verb::Sink => Err(Error::Conflict("the entry already exists".into())),
                Verb::Source => Ok(self.0.clone()),
                other => panic!("unexpected verb: {other:?}"),
            }
        }
    }

    #[test]
    fn reused_entries_record_the_size_that_will_be_read_back() {
        let mut snapshot = small_snapshot();
        snapshot.digest = Some("digest".into());
        let hash = "0".repeat(64);
        snapshot
            .insert("urn:example:new", hash.clone(), vec![1.0])
            .unwrap();
        let stored_bytes = embedding_bytes("a", "digest", &hash, &[-1.0]).unwrap();
        let expected = stored_bytes.len();
        let issuer = ExistingEntry(Representation::new(
            ikigai_core::ReprType::new("text/plain"),
            stored_bytes,
        ));
        let request = Request::new(Verb::Sink, iri("urn:vector:index:name:a").unwrap());
        let bindings = ikigai_core::Bindings::default();
        let cap = ikigai_core::Capability::root();
        let inv = Invocation::with_issuer(&request, &bindings, &cap, &issuer);
        futures::executor::block_on(save_embeddings(
            &inv,
            &mut snapshot,
            false,
            &Stored::Missing,
        ))
        .unwrap();
        assert_eq!(snapshot.embeddings[&hash].as_slice(), &[-1.0]);
        assert_eq!(snapshot.sizes[&hash], expected);
    }

    #[test]
    fn publication_counts_the_encoded_list_and_entries_before_sinking_the_list() {
        let mut snapshot = small_snapshot();
        snapshot.digest = Some("digest".into());
        let hash = "0".repeat(64);
        snapshot
            .members
            .insert("urn:example:held".into(), hash.clone());
        // Entry bytes fit on their own. Inject the already-accounted size, without
        // allocating it, to check the independent size gate at publication.
        snapshot.sizes.insert(hash, MAX_STATE_BYTES - 1);
        let request = Request::new(Verb::Sink, iri("urn:vector:index:name:a").unwrap());
        let bindings = ikigai_core::Bindings::default();
        let cap = ikigai_core::Capability::root();
        let inv = Invocation::detached(&request, &bindings, &cap);
        let error = futures::executor::block_on(save(
            &inv,
            "a",
            &Stored::Missing,
            Some(&mut snapshot),
            None,
            false,
        ))
        .unwrap_err();
        assert!(
            error.to_string().contains("exceeds 67108864 bytes"),
            "{error}"
        );
    }

    #[test]
    fn rebuild_counts_encoded_entries_before_sinking_any() {
        let mut snapshot = small_snapshot();
        let hash = "0".repeat(64);
        snapshot.sizes.insert(hash.clone(), MAX_STATE_BYTES - 128);
        snapshot.members.insert("urn:example:old".into(), hash);
        let error = snapshot
            .insert_rebuilt("urn:example:new", "digest", "f".repeat(64), vec![1.0])
            .unwrap_err();
        assert!(
            error.to_string().contains("exceeds 67108864 bytes"),
            "{error}"
        );
    }

    #[test]
    fn a_refresh_reserves_for_the_new_hash_and_keeps_shared_hashes() {
        let mut snapshot = small_snapshot();
        let old = "0".repeat(64);
        let held = "1".repeat(64);
        let replacement = "2".repeat(64);
        snapshot
            .members
            .insert("urn:example:old".into(), old.clone());
        snapshot
            .members
            .insert("urn:example:held".into(), held.clone());
        snapshot.sizes.insert(old.clone(), 160);
        let list_room = ("urn:example:old".len() + "urn:example:held".len()) + 160 + 4096;
        snapshot
            .sizes
            .insert(held.clone(), MAX_STATE_BYTES - list_room - 200);
        snapshot.check_room(None).unwrap();
        assert!(snapshot
            .check_room(Some(("urn:example:old", &replacement)))
            .is_err());
        assert!(snapshot
            .check_room(Some(("urn:example:old", &held)))
            .is_ok());

        snapshot.members.insert("urn:example:other".into(), old);
        assert!(snapshot
            .check_room(Some(("urn:example:old", &held)))
            .is_err());
    }

    #[test]
    fn the_documented_768_dimensional_edge_includes_list_bytes() {
        let declaration = Declaration::parse(
            "a",
            br#"@prefix v: <https://ikigai-rs.dev/ns/vector#> .
            <> v:model "m"; v:dimensions 768."#,
        )
        .unwrap();
        let mut snapshot = Snapshot::empty(&declaration);
        snapshot.digest = Some("sha256:example".into());
        for i in 0..4995 {
            let hash = format!("{i:064x}");
            let name = format!("urn:example:passage:{i:020}");
            assert_eq!(name.len(), 40);
            snapshot.members.insert(name, hash.clone());
            snapshot.sizes.insert(hash, snapshot.reservation());
        }
        snapshot.check_room(None).unwrap();
        let list_bytes = VERSION.len() + 65 + serde_json::to_vec(&snapshot).unwrap().len();
        snapshot.check_stored_size(list_bytes).unwrap();

        // The previous README promised 5,041 at this dimension by omitting list bytes.
        for i in 4995..5041 {
            let hash = format!("{i:064x}");
            snapshot
                .members
                .insert(format!("urn:example:passage:{i:020}"), hash.clone());
            snapshot.sizes.insert(hash, snapshot.reservation());
        }
        let list_bytes = VERSION.len() + 65 + serde_json::to_vec(&snapshot).unwrap().len();
        assert!(snapshot.check_stored_size(0).is_ok());
        assert!(snapshot.check_stored_size(list_bytes).is_err());
    }
}
