mod common;

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use common::*;
use ikigai_core::{
    ArgSpec, Denial, Description, EndpointSpace, Error, FnEndpoint, ReprType, Representation,
    UriTemplate, Verb,
};
use ikigai_vector::{
    read_index_scope, write_index_scope, Vectors, MODEL_DIGEST_TEMPLATE, STATE_TEMPLATE,
    STORED_EMBEDDING_TEMPLATE,
};

const P1: &str = "vec:1,0,0,0";
const P2: &str = "vec:0,1,0,0";

#[derive(Clone, Default)]
struct Mount {
    files: Arc<Mutex<BTreeMap<String, Representation>>>,
    reads: Arc<Mutex<Vec<String>>>,
    embeddings: Arc<Mutex<BTreeMap<String, Representation>>>,
    fail_before_publish: Arc<AtomicBool>,
    fail_member_list: Arc<AtomicBool>,
    fail_read: Arc<AtomicBool>,
    ignore_state_if_match: Arc<AtomicBool>,
    missing_if_match_is_not_found: bool,
    retry_list_reads: Arc<Mutex<usize>>,
    retry_reads: Arc<Mutex<usize>>,
    fail_delete: Arc<AtomicBool>,
    delete_not_found: Arc<AtomicBool>,
    published: Arc<AtomicBool>,
    collection_observed: Arc<Mutex<Vec<(u64, u32)>>>,
    collection_reply: Arc<Mutex<Option<Result<Representation, Error>>>>,
    accept_empty_body: Arc<AtomicBool>,
    absent_body_conditions: Arc<Mutex<Vec<bool>>>,
    entry_reads: Arc<AtomicUsize>,
    typed_state: bool,
    deny_entry_hash: Arc<Mutex<Option<String>>>,
    digest_override: Arc<Mutex<Option<String>>>,
    digest_sequence: Arc<Mutex<VecDeque<String>>>,
    write_unavailable: Arc<AtomicBool>,
    over_budget: Arc<AtomicBool>,
    written: Arc<AtomicUsize>,
    /// Served once, in place of the member list: a reader that read before a writer published.
    stale_once: Arc<Mutex<Option<Representation>>>,
    after_publish: Arc<Mutex<Option<Representation>>>,
}

fn file(bytes: Vec<u8>) -> Representation {
    Representation::new(ReprType::new("text/plain"), bytes).cacheable()
}

impl Mount {
    fn host(&self) -> Host {
        self.host_with(Vectors::new(), "flat")
    }

    fn host_with(&self, vectors: Vectors, backend: &str) -> Host {
        self.bind(vectors.with_persistence(), backend)
    }

    /// The mounts bound, with no opt-in from the module.
    fn bind(&self, vectors: Vectors, backend: &str) -> Host {
        let mount = self.clone();
        let embedding_mount = self.clone();
        let digest_override = self.digest_override.clone();
        let digest_sequence = self.digest_sequence.clone();
        Host::with_mounts(vectors, backend, move |digest| {
            let state = FnEndpoint::new("state", move |inv| {
                let n = inv.bindings.get("n").unwrap();
                if !inv.capability.allows(&write_index_scope(n))
                    && (inv.request.verb == Verb::Sink
                        || !inv.capability.allows(&read_index_scope(n)))
                {
                    return Err(Error::Denied(Denial::from(
                        "this caller cannot access this state",
                    )));
                }
                let mut files = mount.files.lock().unwrap();
                if inv.request.verb == Verb::Source {
                    if mount.published.swap(false, Ordering::SeqCst) {
                        mount.collection_observed.lock().unwrap().push((
                            inv.memory_budget().unwrap().remaining(),
                            inv.retry_budget()
                                .map_or(u32::MAX, |budget| budget.remaining()),
                        ));
                        if let Some(reply) = mount.collection_reply.lock().unwrap().take() {
                            return reply;
                        }
                    }
                    if mount.fail_read.load(Ordering::SeqCst) {
                        return Err(Error::Endpoint("mount read failed".into()));
                    }
                    mount.reads.lock().unwrap().push(n.to_string());
                    let mut retries = mount.retry_list_reads.lock().unwrap();
                    if *retries > 0 {
                        *retries -= 1;
                        return Err(Error::Endpoint(format!(
                            "`{n}` changed on disk while the request was being served; retry"
                        )));
                    }
                    if let Some(stale) = mount.stale_once.lock().unwrap().take() {
                        return Ok(stale);
                    }
                    return files
                        .get(n)
                        .cloned()
                        .ok_or_else(|| Error::NotFound(n.to_string()));
                }
                if mount.write_unavailable.load(Ordering::SeqCst) {
                    return Err(Error::Unavailable("the mount is temporarily locked".into()));
                }
                if mount.over_budget.load(Ordering::SeqCst) {
                    return Err(Error::OverBudget {
                        detail: "mount quota".into(),
                    });
                }
                if mount.missing_if_match_is_not_found
                    && !files.contains_key(n)
                    && inv.request.args.contains_key("if-match")
                {
                    return Err(Error::NotFound(n.to_owned()));
                }
                let bytes = match inv.inline_arg("content") {
                    Ok(bytes) => bytes.to_vec(),
                    Err(error) => {
                        mount
                            .absent_body_conditions
                            .lock()
                            .unwrap()
                            .push(inv.request.args.contains_key("if-match"));
                        if !mount.accept_empty_body.load(Ordering::SeqCst) {
                            return Err(error);
                        }
                        Vec::new()
                    }
                };
                let matches = match files.get(n) {
                    Some(current) => {
                        mount.ignore_state_if_match.load(Ordering::SeqCst)
                            || inv.inline_str("if-match").ok()
                                == Some(&current.content_id().to_string())
                    }
                    None => inv.inline_str("if-none-match").ok() == Some("*"),
                };
                if !matches {
                    return Err(Error::Conflict(format!("state of {n} changed")));
                }
                if mount.fail_before_publish.load(Ordering::SeqCst)
                    || mount.fail_member_list.load(Ordering::SeqCst)
                {
                    return Err(Error::Endpoint("staging did not finish".to_string()));
                }
                mount.written.fetch_add(bytes.len(), Ordering::SeqCst);
                let published = if mount.typed_state {
                    Representation::new(ReprType::new("text/plain;charset=utf-8"), bytes)
                } else {
                    file(bytes)
                };
                files.insert(n.to_string(), published);
                mount.published.store(true, Ordering::SeqCst);
                if let Some(concurrent) = mount.after_publish.lock().unwrap().take() {
                    files.insert(n.to_string(), concurrent);
                }
                Ok(file(Vec::new()))
            })
            .with_description(
                Description::new("state")
                    .verb(Verb::Source)
                    .verb(Verb::Sink)
                    .input(ArgSpec::new("n").class(XSD_STRING).binding())
                    .input(ArgSpec::new("content").class(XSD_STRING).optional())
                    .input(ArgSpec::new("if-match").class(XSD_STRING).optional())
                    .input(ArgSpec::new("if-none-match").class(XSD_STRING).optional())
                    .output("text/plain"),
            );
            let embedding = FnEndpoint::new("stored-embedding", move |inv| {
                let n = inv.bindings.get("n").unwrap();
                if !inv.capability.allows(&write_index_scope(n))
                    && (inv.request.verb == Verb::Sink
                        || !inv.capability.allows(&read_index_scope(n)))
                {
                    return Err(Error::Denied(Denial::from(
                        "this caller cannot access this embedding",
                    )));
                }
                let key = format!(
                    "{}:{}:{}",
                    n,
                    inv.bindings.get("d").unwrap(),
                    inv.bindings.get("h").unwrap()
                );
                let mut entries = embedding_mount.embeddings.lock().unwrap();
                if inv.request.verb == Verb::Source {
                    embedding_mount.entry_reads.fetch_add(1, Ordering::SeqCst);
                    let mut retries = embedding_mount.retry_reads.lock().unwrap();
                    if *retries > 0 {
                        *retries -= 1;
                        return Err(Error::Conflict(format!(
                            "`{key}` changed while read; read it again"
                        )));
                    }
                    return entries.get(&key).cloned().ok_or(Error::NotFound(key));
                }
                if inv.request.verb == Verb::Delete {
                    if embedding_mount.delete_not_found.load(Ordering::SeqCst) {
                        entries.remove(&key);
                        return Err(Error::NotFound(key));
                    }
                    if embedding_mount.fail_delete.load(Ordering::SeqCst) {
                        return Err(Error::Denied("the caller lacks the delete grant".into()));
                    }
                    return entries
                        .remove(&key)
                        .map(|_| file(Vec::new()))
                        .ok_or(Error::NotFound(key));
                }
                if embedding_mount.deny_entry_hash.lock().unwrap().as_deref()
                    == inv.bindings.get("h")
                {
                    return Err(Error::Denied("the caller cannot sink this entry".into()));
                }
                if embedding_mount.missing_if_match_is_not_found
                    && !entries.contains_key(&key)
                    && inv.request.args.contains_key("if-match")
                {
                    return Err(Error::NotFound(key));
                }
                if let Some(existing) = entries.get(&key) {
                    if inv.inline_str("if-match").ok() != Some(&existing.content_id().to_string()) {
                        return Err(Error::Conflict("embedding already exists".into()));
                    }
                } else if inv.inline_str("if-none-match").ok() != Some("*") {
                    return Err(Error::Conflict("embedding is missing".into()));
                }
                if embedding_mount.fail_before_publish.load(Ordering::SeqCst) {
                    return Err(Error::Endpoint("staging did not finish".into()));
                }
                let bytes = inv.inline_arg("content")?.to_vec();
                embedding_mount
                    .written
                    .fetch_add(bytes.len(), Ordering::SeqCst);
                entries.insert(key, file(bytes));
                Ok(file(Vec::new()))
            })
            .with_description(
                Description::new("stored-embedding")
                    .verb(Verb::Source)
                    .verb(Verb::Sink)
                    .verb(Verb::Delete)
                    .input(ArgSpec::new("n").class(XSD_STRING).binding())
                    .input(ArgSpec::new("d").class(XSD_STRING).binding())
                    .input(ArgSpec::new("h").class(XSD_STRING).binding())
                    .input(ArgSpec::new("content").class(XSD_STRING).optional())
                    .input(ArgSpec::new("if-none-match").class(XSD_STRING).optional())
                    .input(ArgSpec::new("if-match").class(XSD_STRING).optional())
                    .output("text/plain"),
            );
            let active_digest = FnEndpoint::new("model-digest", move |inv| {
                let n = inv.bindings.get("n").unwrap();
                if !inv.capability.allows(&read_index_scope(n))
                    && !inv.capability.allows(&write_index_scope(n))
                {
                    return Err(Error::Denied(Denial::from(
                        "this caller cannot read the digest",
                    )));
                }
                let _ = inv.inline_str("model")?;
                if let Some(next) = digest_sequence.lock().unwrap().pop_front() {
                    return Ok(Representation::new(
                        ReprType::new("text/plain"),
                        next.into_bytes(),
                    ));
                }
                let active = digest_override
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or_else(|| digest.lock().unwrap().clone());
                Ok(file(active.into_bytes()).depends_on(INSTALLED))
            })
            .with_description(
                Description::new("model-digest")
                    .verb(Verb::Source)
                    .input(ArgSpec::new("n").class(XSD_STRING).binding())
                    .input(ArgSpec::new("model").class(XSD_STRING))
                    .input(ArgSpec::new("provider").class(XSD_STRING).optional())
                    .output("text/plain"),
            );
            EndpointSpace::new()
                .bind(UriTemplate::parse(STATE_TEMPLATE).unwrap(), state)
                .bind(
                    UriTemplate::parse(STORED_EMBEDDING_TEMPLATE).unwrap(),
                    embedding,
                )
                .bind(
                    UriTemplate::parse(MODEL_DIGEST_TEMPLATE).unwrap(),
                    active_digest,
                )
        })
    }

    fn bytes(&self, n: &str) -> Vec<u8> {
        self.files.lock().unwrap()[n].bytes.to_vec()
    }

    fn replace(&self, n: &str, bytes: Vec<u8>) {
        self.files
            .lock()
            .unwrap()
            .insert(n.to_string(), file(bytes));
    }
}

fn exists(host: &Host, n: &str, p: &str) -> Result<String, Error> {
    host.issue(member(Verb::Exists, n, p), &reader(n))
        .map(|r| text(&r))
}

fn describe(host: &Host, n: &str) -> Result<String, Error> {
    host.issue(
        request(Verb::Source, &format!("urn:vector:index:name:{n}"), &[]),
        &reader(n),
    )
    .map(|r| text(&r))
}

#[test]
fn members_survive_a_restart() {
    let mount = Mount::default();
    let first = mount.host();
    first.put_passage("p1", P1);
    first.put_passage("p2", P2);
    first.put_passage("duplicate", P1);
    for p in ["p1", "p2", "duplicate"] {
        first.add("a", p, &writer("a")).unwrap();
    }
    let before = first.nearest("a", P1, "2", None, &reader("a")).unwrap();
    let description = describe(&first, "a").unwrap();
    assert!(description.ends_with("\nthe index is persisted\n"));
    assert_eq!(first.embeds.load(Ordering::SeqCst), 2);

    // New Vectors, kernel, declaration/passage maps and embed stub, same atomic mount.
    let restarted = mount.host();
    assert_eq!(exists(&restarted, "a", "p1").unwrap(), "true");
    assert_eq!(describe(&restarted, "a").unwrap(), description);
    assert_eq!(
        restarted.nearest("a", P1, "2", None, &reader("a")).unwrap(),
        before
    );
    assert_eq!(restarted.embeds.load(Ordering::SeqCst), 0);

    let bytes = mount.bytes("a");
    let data = String::from_utf8(bytes).unwrap();
    assert_eq!(data.lines().next(), Some("ikigai-vector-state 1"));
    assert!(!data.contains(P1));
    assert!(!data.contains(P2));
    let body: serde_json::Value = serde_json::from_str(data.lines().nth(2).unwrap()).unwrap();
    assert_eq!(body["digest"], DIGEST);
    let name = ikigai_vector::embedding_name("m", P1);
    let hash = name.rsplit(':').next().unwrap();
    assert_eq!(body["members"][passage("p1")], hash);
    assert_eq!(body["members"][passage("duplicate")], hash);
    let entries = mount.embeddings.lock().unwrap();
    assert_eq!(entries.len(), 2);
    for entry in entries.values() {
        let data = std::str::from_utf8(&entry.bytes).unwrap();
        assert_eq!(data.lines().next(), Some("ikigai-vector-embedding 1"));
        assert!(!data.contains(P1));
        assert!(!data.contains(P2));
    }
    drop(entries);

    // A genuinely new query still needs its own embedding, never a passage re-embed.
    restarted
        .nearest("a", "new query", "1", None, &reader("a"))
        .unwrap();
    assert_eq!(*restarted.embedded.lock().unwrap(), ["new query"]);
}

#[test]
fn changed_digest_refuses_until_rebuilt_and_delete_survives() {
    let mount = Mount::default();
    let first = mount.host();
    first.put_passage("p1", P1);
    first.put_passage("p2", P2);
    first.add("a", "p1", &writer("a")).unwrap();
    first.add("a", "p2", &writer("a")).unwrap();

    let restarted = mount.host();
    restarted.set_digest(OTHER_DIGEST);
    let message = format!(
        "index `a` holds vectors from model m digest {DIGEST}, but the current digest is \
         {OTHER_DIGEST}; vectors from two digests are never compared, so rebuild it with `sink urn:vector:index:name:a`"
    );
    for result in [
        describe(&restarted, "a"),
        exists(&restarted, "a", "p1"),
        restarted.nearest("a", P1, "1", None, &reader("a")),
        restarted.add("a", "not-even-read", &writer("a")),
    ] {
        assert!(matches!(result, Err(Error::Conflict(detail)) if detail == message));
    }
    assert_eq!(restarted.embeds.load(Ordering::SeqCst), 0);
    restarted.remove("a", "p2", &writer("a")).unwrap();
    let after_delete = mount.host();
    assert_eq!(exists(&after_delete, "a", "p1").unwrap(), "true");
    assert_eq!(exists(&after_delete, "a", "p2").unwrap(), "false");
    assert_eq!(after_delete.embeds.load(Ordering::SeqCst), 0);

    restarted.put_passage("p1", P2);
    restarted.rebuild("a", &writer("a")).unwrap();
    assert_eq!(restarted.embeds.load(Ordering::SeqCst), 1);

    let after = mount.host();
    after.set_digest(OTHER_DIGEST);
    assert_eq!(exists(&after, "a", "p2").unwrap(), "false");
    assert_eq!(exists(&after, "a", "p1").unwrap(), "true");
    assert!(describe(&after, "a").unwrap().contains(OTHER_DIGEST));
    assert!(after
        .nearest("a", P2, "1", None, &reader("a"))
        .unwrap()
        .contains("score 1.000000"));
    assert_eq!(after.embeds.load(Ordering::SeqCst), 0);
    // The stored answer is also invalidated when the model changes without a restart.
    after.set_digest(DIGEST);
    assert!(matches!(describe(&after, "a"), Err(Error::Conflict(_))));
}

#[test]
fn corrupt_and_truncated_state_refuse_and_rebuild_repairs() {
    let mount = Mount::default();
    let first = mount.host();
    first.put_passage("p1", P1);
    first.add("a", "p1", &writer("a")).unwrap();
    let good = mount.bytes("a");
    let mut corrupt = good.clone();
    let offset = corrupt.iter().rposition(|b| *b == b'1').unwrap();
    corrupt[offset] = b'2';
    for bytes in [corrupt, good[..good.len() - 1].to_vec()] {
        mount.replace("a", bytes);
        let restarted = mount.host();
        for result in [
            exists(&restarted, "a", "p1"),
            describe(&restarted, "a"),
            restarted.nearest("a", P1, "1", None, &reader("a")),
            restarted.add("a", "p1", &writer("a")),
            restarted.remove("a", "p1", &writer("a")),
        ] {
            assert!(matches!(result, Err(Error::Endpoint(detail)) if detail ==
                "the stored state of index `a` cannot be read; rebuild it with `sink urn:vector:index:name:a` to repair it"));
        }
        assert_eq!(restarted.embeds.load(Ordering::SeqCst), 0);
        let rebuilt = restarted.rebuild("a", &writer("a")).unwrap();
        assert!(
            rebuilt.contains("the unreadable member list was discarded, so add its passages again")
        );
        assert_eq!(exists(&mount.host(), "a", "p1").unwrap(), "false");
        assert!(describe(&mount.host(), "a")
            .unwrap()
            .contains("\n0 members\n"));
    }
}

#[test]
fn interrupted_replacement_preserves_the_previous_snapshot() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.put_passage("p2", P2);
    host.add("a", "p1", &writer("a")).unwrap();
    let before = mount.bytes("a");
    mount.fail_before_publish.store(true, Ordering::SeqCst);
    assert!(
        matches!(host.add("a", "p2", &writer("a")), Err(Error::Endpoint(detail)) if detail
        == "the stored state of index `a` could not be written; restore write access to its state and stored-embedding mounts, then retry the write")
    );
    assert_eq!(mount.bytes("a"), before);
    assert_eq!(exists(&host, "a", "p2").unwrap(), "false");
    assert_eq!(exists(&mount.host(), "a", "p1").unwrap(), "true");
}

#[test]
fn indexes_never_read_each_others_state_and_writes_refuse_before_embedding() {
    let mount = Mount::default();
    let first = mount.host();
    first.put_passage("p1", P1);
    first.put_passage("p2", P2);
    first.add("a", "p1", &writer("a")).unwrap();
    first.add("b", "p2", &writer("b")).unwrap();

    let restarted = mount.host();
    mount.reads.lock().unwrap().clear();
    assert_eq!(exists(&restarted, "a", "p1").unwrap(), "true");
    assert_eq!(exists(&restarted, "a", "p2").unwrap(), "false");
    assert!(mount.reads.lock().unwrap().iter().all(|n| n == "a"));
    assert_eq!(exists(&restarted, "b", "p1").unwrap(), "false");
    assert_eq!(exists(&restarted, "b", "p2").unwrap(), "true");

    mount.reads.lock().unwrap().clear();
    for cap in [reader("a"), writer("b")] {
        assert!(matches!(
            restarted.add("a", "p1", &cap),
            Err(Error::Denied(_))
        ));
        assert!(matches!(
            restarted.remove("a", "p1", &cap),
            Err(Error::Denied(_))
        ));
        assert!(matches!(
            restarted.rebuild("a", &cap),
            Err(Error::Denied(_))
        ));
    }
    assert!(mount.reads.lock().unwrap().is_empty());
    assert_eq!(restarted.embeds.load(Ordering::SeqCst), 0);
}

#[test]
fn no_mount_leaves_indexes_volatile_even_when_persistence_is_enabled() {
    for vectors in [Vectors::new(), Vectors::new().with_persistence()] {
        let host = Host::with(vectors, "flat");
        host.put_passage("p1", P1);
        host.add("a", "p1", &writer("a")).unwrap();
        assert!(describe(&host, "a")
            .unwrap()
            .ends_with("\nthe index is not persisted\n"));
        assert_eq!(exists(&Host::new(), "a", "p1").unwrap(), "false");
    }
}

#[test]
fn bound_mounts_without_the_opt_in_leave_indexes_volatile() {
    let mount = Mount::default();
    let host = mount.bind(Vectors::new(), "flat");
    host.put_passage("p1", P1);
    host.add("a", "p1", &writer("a")).unwrap();
    assert!(describe(&host, "a")
        .unwrap()
        .ends_with("\nthe index is not persisted\n"));
    assert!(mount.files.lock().unwrap().is_empty());
    assert!(mount.embeddings.lock().unwrap().is_empty());
    assert_eq!(
        exists(&mount.bind(Vectors::new(), "flat"), "a", "p1").unwrap(),
        "false"
    );
}

#[test]
fn a_different_backend_does_not_persist() {
    let mount = Mount::default();
    let vectors = || Vectors::new().with_backend("other", flat_factory());
    let host = mount.host_with(vectors(), "other");
    host.put_passage("p1", P1);
    host.add("a", "p1", &writer("a")).unwrap();
    assert!(describe(&host, "a")
        .unwrap()
        .ends_with("\nthe index is not persisted\n"));
    assert!(mount.files.lock().unwrap().is_empty());
    assert_eq!(
        exists(&mount.host_with(vectors(), "other"), "a", "p1").unwrap(),
        "false"
    );
}

#[test]
fn a_concurrent_commit_is_not_overwritten_by_a_stale_writer() {
    let mount = Mount::default();
    let first = mount.host();
    first.put_passage("p1", P1);
    first.put_passage("p2", P2);
    first.add("a", "p1", &writer("a")).unwrap();
    // Cache the old snapshot under the writer before a different kernel writes.
    assert_eq!(
        first.remove("a", "missing", &writer("a")).unwrap(),
        "urn:example:passage:missing is not a member of index a: 1 member\n"
    );
    let second = mount.host();
    second.remove("a", "p1", &writer("a")).unwrap();
    assert!(matches!(
        first.add("a", "p2", &writer("a")),
        Err(Error::Conflict(why)) if why == "the stored state of index `a` changed before the write was published; sink it again"
    ));
    let restarted = mount.host();
    assert_eq!(exists(&restarted, "a", "p1").unwrap(), "false");
    assert_eq!(exists(&restarted, "a", "p2").unwrap(), "false");
}

#[test]
fn past_the_snapshot_limit_is_refused_in_words() {
    let mount = Mount::default();
    mount.replace("a", vec![0; ikigai_vector::MAX_STATE_BYTES + 1]);
    let host = mount.host();
    assert!(
        matches!(describe(&host, "a"), Err(Error::Endpoint(detail)) if detail ==
        "the stored state of index `a` exceeds 67108864 bytes; use fewer members or lower-dimensional embeddings, or rebuild it with `sink urn:vector:index:name:a` to replace it")
    );
    assert!(host
        .rebuild("a", &writer("a"))
        .unwrap()
        .contains("the unreadable member list was discarded, so add its passages again"));
    assert_eq!(exists(&mount.host(), "a", "p1").unwrap(), "false");
}

#[test]
fn an_unavailable_digest_prevents_restoring_vectors() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.add("a", "p1", &writer("a")).unwrap();
    let restarted = mount.host();
    restarted.set_digest("");
    assert!(
        matches!(restarted.nearest("a", P1, "1", None, &reader("a")), Err(Error::Endpoint(detail)) if detail ==
        "the current model digest of index `a` is unavailable; check its model digest mount")
    );
    assert_eq!(restarted.embeds.load(Ordering::SeqCst), 0);
}

#[test]
fn rebuilding_into_another_backend_retires_the_old_snapshot() {
    let mount = Mount::default();
    let host = mount.host_with(Vectors::new().with_backend("other", flat_factory()), "flat");
    host.put_passage("p1", P1);
    host.add("a", "p1", &writer("a")).unwrap();
    host.declare("a", &declaration("other", Some(5)));
    assert!(matches!(
        host.add("a", "p1", &writer("a")),
        Err(Error::Conflict(_))
    ));
    host.rebuild("a", &writer("a")).unwrap();
    assert!(mount.embeddings.lock().unwrap().is_empty());
    assert!(describe(&host, "a")
        .unwrap()
        .ends_with("\nthe index is not persisted\n"));
    assert_eq!(exists(&host, "a", "p1").unwrap(), "true");
    assert_eq!(
        exists(
            &mount.host_with(
                Vectors::new().with_backend("other", flat_factory()),
                "other"
            ),
            "a",
            "p1"
        )
        .unwrap(),
        "false"
    );
    host.declare("a", &declaration("flat", Some(5)));
    host.rebuild("a", &writer("a")).unwrap();
    assert_eq!(exists(&mount.host(), "a", "p1").unwrap(), "true");
}

#[test]
fn corrupt_embedding_refuses_and_rebuild_repairs_it() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.add("a", "p1", &writer("a")).unwrap();
    {
        let mut entries = mount.embeddings.lock().unwrap();
        let entry = entries.values_mut().next().unwrap();
        let mut bytes = entry.bytes.to_vec();
        let checksum = bytes.iter().position(|b| *b == b'\n').unwrap() + 1;
        bytes[checksum] = if bytes[checksum] == b'0' { b'1' } else { b'0' };
        *entry = file(bytes);
    }
    let restarted = mount.host();
    assert!(
        matches!(exists(&restarted, "a", "p1"), Err(Error::Endpoint(why)) if why.contains("rebuild") && why.contains("index `a`"))
    );
    assert_eq!(restarted.embeds.load(Ordering::SeqCst), 0);
    restarted.put_passage("p1", P1);
    restarted.rebuild("a", &writer("a")).unwrap();
    assert_eq!(exists(&mount.host(), "a", "p1").unwrap(), "true");
}

#[test]
fn thousands_of_768_dimensional_members_survive_restart() {
    let mount = Mount::default();
    let host = mount.host();
    let declaration = declaration("flat", Some(5)).replace("dimensions 4", "dimensions 768");
    host.declare("a", &declaration);
    let writer = writer("a");
    for i in 0..5000 {
        let id = format!("p{i:04}");
        let passage = format!("vec768:{i}");
        host.put_passage(&id, &passage);
        let before = mount.written.load(Ordering::SeqCst);
        let started = std::time::Instant::now();
        host.add("a", &id, &writer).unwrap();
        if i == 4994 {
            // The documented conservative edge includes the encoded member list.
            let at_edge = mount.host();
            assert!(describe(&at_edge, "a")
                .unwrap()
                .contains("\n4995 members\n"));
            assert_eq!(at_edge.embeds.load(Ordering::SeqCst), 0);
        }
        if i == 4999 {
            eprintln!(
                "5000th add: {:?}, {} bytes written",
                started.elapsed(),
                mount.written.load(Ordering::SeqCst) - before
            );
        }
    }
    let restart = mount.host();
    restart.declare("a", &declaration);
    let started = std::time::Instant::now();
    assert!(restart
        .nearest("a", "vec768:0", "1", None, &reader("a"))
        .is_ok());
    eprintln!("first nearest after restart: {:?}", started.elapsed());
    assert_eq!(restart.embeds.load(Ordering::SeqCst), 0);
    assert_eq!(mount.embeddings.lock().unwrap().len(), 5000);
    assert!(mount.bytes("a").len() < 1024 * 1024);
    restart.remove("a", "p0000", &writer).unwrap();
    assert_eq!(exists(&mount.host(), "a", "p0000").unwrap(), "false");
}

#[test]
fn failed_member_list_write_leaves_last_complete_index_readable() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.put_passage("p2", P2);
    host.add("a", "p1", &writer("a")).unwrap();
    let before = mount.bytes("a");
    mount.fail_member_list.store(true, Ordering::SeqCst);
    assert!(host.add("a", "p2", &writer("a")).is_err());
    assert_eq!(mount.bytes("a"), before);
    assert_eq!(mount.embeddings.lock().unwrap().len(), 2);
    let restart = mount.host();
    assert_eq!(exists(&restart, "a", "p1").unwrap(), "true");
    assert_eq!(exists(&restart, "a", "p2").unwrap(), "false");
}

#[test]
fn an_unavailable_digest_is_refused_before_embedding_a_new_member() {
    let mount = Mount::default();
    let host = mount.host();
    host.set_digest("");
    host.put_passage("p1", P1);
    assert!(
        matches!(host.add("a", "p1", &writer("a")), Err(Error::Endpoint(why)) if why.contains("digest") && why.contains("index `a`"))
    );
    assert_eq!(host.embeds.load(Ordering::SeqCst), 0);
    assert!(mount.files.lock().unwrap().is_empty());
}

#[test]
fn add_past_the_active_state_bound_refuses_before_embedding() {
    let mount = Mount::default();
    let seed = mount.host();
    seed.declare(
        "a",
        &declaration("flat", Some(5)).replace("dimensions 4", "dimensions 65536"),
    );
    for i in 0..100 {
        let id = format!("p{i}");
        seed.put_passage(&id, &format!("vec65536:{i}"));
        if seed.add("a", &id, &writer("a")).is_err() {
            assert!(i > 64);
            break;
        }
        assert!(i < 99, "the fixture must reach the bound");
    }
    let host = mount.host();
    host.declare(
        "a",
        &declaration("flat", Some(5)).replace("dimensions 4", "dimensions 65536"),
    );
    host.put_passage("new", P1);
    assert!(
        matches!(host.add("a", "new", &writer("a")), Err(Error::Endpoint(why)) if why.contains("exceeds 67108864 bytes") && why.contains("index `a`"))
    );
    assert_eq!(host.embeds.load(Ordering::SeqCst), 0);
}

#[test]
fn mount_read_failure_never_looks_like_an_empty_index() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.add("a", "p1", &writer("a")).unwrap();
    mount.fail_read.store(true, Ordering::SeqCst);
    let restarted = mount.host();
    assert!(
        matches!(exists(&restarted, "a", "p1"), Err(Error::Endpoint(why)) if why.contains("index `a`") && why.contains("rebuild"))
    );
    assert!(matches!(
        restarted.rebuild("a", &writer("a")),
        Err(Error::Endpoint(_))
    ));
    assert_eq!(restarted.embeds.load(Ordering::SeqCst), 0);
}

#[test]
fn mount_quota_refusal_names_the_index_and_quota() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    mount.over_budget.store(true, Ordering::SeqCst);
    assert!(
        matches!(host.add("a", "p1", &writer("a")), Err(Error::Endpoint(why)) if why.contains("quota") && why.contains("index `a`"))
    );
    assert!(mount.files.lock().unwrap().is_empty());
}

#[test]
fn an_oversized_member_list_is_refused_and_can_be_rebuilt() {
    let mount = Mount::default();
    mount.replace("a", vec![0; ikigai_vector::MAX_MEMBER_LIST_BYTES + 1]);
    let host = mount.host();
    assert!(
        matches!(describe(&host, "a"), Err(Error::Endpoint(why)) if why.contains("member list of index `a`") && why.contains("8388608 bytes") && why.contains("rebuild"))
    );
    assert!(host
        .rebuild("a", &writer("a"))
        .unwrap()
        .contains("the unreadable member list was discarded, so add its passages again"));
    assert_eq!(exists(&mount.host(), "a", "p1").unwrap(), "false");
}

#[test]
fn rebuild_repairs_a_well_formed_but_different_embedding() {
    let mount = Mount::default();
    let first = mount.host();
    first.put_passage("p1", P1);
    first.add("a", "p1", &writer("a")).unwrap();
    let mut entries = mount.embeddings.lock().unwrap();
    let entry = entries.values_mut().next().unwrap();
    let mut json = stored_json(&entry.bytes);
    json["vector"] = serde_json::json!([0.0, 1.0, 0.0, 0.0]);
    *entry = file(versioned_json("ikigai-vector-embedding 1", &json));
    drop(entries);
    let restart = mount.host();
    restart.put_passage("p1", P1);
    restart.rebuild("a", &writer("a")).unwrap();
    assert!(mount
        .host()
        .nearest("a", P2, "1", None, &reader("a"))
        .unwrap()
        .contains("score 0.000000"));
    assert_eq!(exists(&mount.host(), "a", "p1").unwrap(), "true");
}

#[test]
fn digest_too_long_for_mount_is_refused_before_embedding() {
    let mount = Mount::default();
    let host = mount.host();
    host.set_digest(&"x".repeat(128));
    host.put_passage("p1", P1);
    assert!(
        matches!(host.add("a", "p1", &writer("a")), Err(Error::Endpoint(why)) if why.contains("digest") && why.contains("127"))
    );
    assert_eq!(host.embeds.load(Ordering::SeqCst), 0);
}

#[test]
fn adding_a_duplicate_text_reuses_a_valid_stored_embedding() {
    let mount = Mount::default();
    let first = mount.host();
    first.put_passage("p1", P1);
    first.add("a", "p1", &writer("a")).unwrap();
    let mut entries = mount.embeddings.lock().unwrap();
    let entry = entries.values_mut().next().unwrap();
    let mut json = stored_json(&entry.bytes);
    json["vector"] = serde_json::json!([0.0, 1.0, 0.0, 0.0]);
    *entry = file(versioned_json("ikigai-vector-embedding 1", &json));
    drop(entries);
    let restart = mount.host();
    restart.put_passage("p2", P1);
    restart.add("a", "p2", &writer("a")).unwrap();
    assert!(restart
        .nearest("a", P2, "1", None, &reader("a"))
        .unwrap()
        .contains("score 1.000000"));
    assert_eq!(exists(&mount.host(), "a", "p2").unwrap(), "true");
}

#[test]
fn a_member_delete_removes_the_entry_the_index_stops_using() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.put_passage("p2", P2);
    host.add("a", "p1", &writer("a")).unwrap();
    host.add("a", "p2", &writer("a")).unwrap();
    assert_eq!(mount.embeddings.lock().unwrap().len(), 2);
    host.remove("a", "p1", &writer("a")).unwrap();
    assert_eq!(mount.embeddings.lock().unwrap().len(), 1);
    assert_eq!(exists(&mount.host(), "a", "p2").unwrap(), "true");
}

#[test]
fn a_rebuild_under_another_digest_removes_the_old_entries() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.add("a", "p1", &writer("a")).unwrap();
    host.set_digest(OTHER_DIGEST);
    host.rebuild("a", &writer("a")).unwrap();
    let keys: Vec<String> = mount.embeddings.lock().unwrap().keys().cloned().collect();
    assert_eq!(keys.len(), 1, "{keys:?}");
    let other = OTHER_DIGEST
        .bytes()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    assert!(keys[0].contains(&other), "{keys:?}");
}

#[test]
fn a_reader_rereads_the_member_list_once_when_a_listed_entry_was_collected() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.put_passage("p2", P2);
    host.add("a", "p1", &writer("a")).unwrap();
    let p1_entry = mount
        .embeddings
        .lock()
        .unwrap()
        .keys()
        .next()
        .unwrap()
        .clone();
    host.add("a", "p2", &writer("a")).unwrap();
    let before = mount.files.lock().unwrap()["a"].clone();
    host.remove("a", "p1", &writer("a")).unwrap();
    // Collected by the removal; removed here too, so the test does not depend on that.
    mount.embeddings.lock().unwrap().remove(&p1_entry);
    // A reader that read the list naming p1 before the removal published.
    // Not cacheable: the writer's sink cut the kernel's copy, so the re-read reaches the mount.
    *mount.stale_once.lock().unwrap() = Some(Representation::new(
        ReprType::new("text/plain"),
        before.bytes.to_vec(),
    ));
    let restart = mount.host();
    assert_eq!(exists(&restart, "a", "p2").unwrap(), "true");
    assert_eq!(restart.embeds.load(Ordering::SeqCst), 0);
}

#[test]
fn a_listed_entry_still_missing_after_one_reread_refuses() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.add("a", "p1", &writer("a")).unwrap();
    mount.embeddings.lock().unwrap().clear();
    let why = describe(&mount.host(), "a").unwrap_err().to_string();
    assert!(why.contains("`a`") && why.contains("rebuild"), "{why}");
}

#[test]
fn collection_keeps_an_entry_named_by_a_concurrent_list() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.put_passage("p9", P1);
    host.add("a", "p1", &writer("a")).unwrap();
    let original = mount.bytes("a");
    host.add("a", "p9", &writer("a")).unwrap();
    let concurrent = file(mount.bytes("a"));
    mount.replace("a", original);
    *mount.after_publish.lock().unwrap() = Some(concurrent);
    mount.host().remove("a", "p1", &writer("a")).unwrap();
    assert_eq!(exists(&mount.host(), "a", "p9").unwrap(), "true");
}

#[test]
fn an_index_accepted_live_fits_after_restart() {
    let mount = Mount::default();
    let host = mount.host();
    host.declare(
        "a",
        &declaration("flat", Some(5)).replace("dimensions 4", "dimensions 65536"),
    );
    for i in 0..70 {
        let id = format!("p{i}");
        host.put_passage(&id, &format!("vec65536:{i}"));
        host.add("a", &id, &writer("a")).unwrap();
    }
    let restart = mount.host();
    assert!(describe(&restart, "a").unwrap().contains("\n70 members\n"));
    assert_eq!(restart.embeds.load(Ordering::SeqCst), 0);
    // A new writer first reads the old entries. It must use their actual sizes, too.
    restart.declare(
        "a",
        &declaration("flat", Some(5)).replace("dimensions 4", "dimensions 65536"),
    );
    restart.put_passage("new", "vec65536:new");
    restart.add("a", "new", &writer("a")).unwrap();
    assert_eq!(exists(&mount.host(), "a", "new").unwrap(), "true");
}

#[test]
fn corrupt_unreferenced_entry_is_replaced_on_add() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    mount.fail_member_list.store(true, Ordering::SeqCst);
    assert!(host.add("a", "p1", &writer("a")).is_err());
    *mount
        .embeddings
        .lock()
        .unwrap()
        .values_mut()
        .next()
        .unwrap() = file(b"garbage".to_vec());
    mount.fail_member_list.store(false, Ordering::SeqCst);
    host.add("a", "p1", &writer("a")).unwrap();
    assert_eq!(exists(&mount.host(), "a", "p1").unwrap(), "true");
}

#[test]
fn retryable_entry_reads_reread_the_list_once_without_rebuild_advice() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.add("a", "p1", &writer("a")).unwrap();
    *mount.retry_reads.lock().unwrap() = 1;
    assert_eq!(exists(&mount.host(), "a", "p1").unwrap(), "true");
    *mount.retry_reads.lock().unwrap() = 2;
    let why = describe(&mount.host(), "a").unwrap_err().to_string();
    assert!(
        why.contains("`a`") && why.contains("retry") && !why.contains("rebuild"),
        "{why}"
    );
    assert_eq!(*mount.retry_reads.lock().unwrap(), 0);
}

#[test]
fn the_second_add_reads_no_entries_with_the_mounts_media_type() {
    let mount = Mount {
        typed_state: true,
        ..Mount::default()
    };
    let host = mount.host();
    host.put_passage("p1", P1);
    host.put_passage("p2", P2);
    host.add("a", "p1", &writer("a")).unwrap();
    host.add("a", "p2", &writer("a")).unwrap();
    assert_eq!(mount.entry_reads.load(Ordering::SeqCst), 0);
}

#[test]
fn a_failed_collection_delete_is_reported_without_failing_the_write() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.add("a", "p1", &writer("a")).unwrap();
    mount.fail_delete.store(true, Ordering::SeqCst);
    assert_eq!(host.remove("a", "p1", &writer("a")).unwrap(),
        "removed urn:example:passage:p1 from index a: 0 members\n1 stored entry could not be removed\n");
    assert_eq!(exists(&mount.host(), "a", "p1").unwrap(), "false");
    assert_eq!(mount.embeddings.lock().unwrap().len(), 1);
}

#[test]
fn a_later_write_on_the_same_index_retries_failed_collection() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.put_passage("p2", P2);
    host.add("a", "p1", &writer("a")).unwrap();
    mount.fail_delete.store(true, Ordering::SeqCst);
    let answer = host.remove("a", "p1", &writer("a")).unwrap();
    assert!(answer.ends_with("1 stored entry could not be removed\n"));

    mount.fail_delete.store(false, Ordering::SeqCst);
    host.add("b", "p2", &writer("b")).unwrap();
    assert_eq!(mount.embeddings.lock().unwrap().len(), 2);
    let answer = host.add("a", "p2", &writer("a")).unwrap();
    assert!(!answer.contains("could not be removed"), "{answer}");
    assert_eq!(mount.embeddings.lock().unwrap().len(), 2);
}

#[test]
fn retrying_collection_keeps_a_relisted_entry() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.add("a", "p1", &writer("a")).unwrap();
    mount.fail_delete.store(true, Ordering::SeqCst);
    let answer = host.remove("a", "p1", &writer("a")).unwrap();
    assert!(answer.ends_with("1 stored entry could not be removed\n"));

    mount.fail_delete.store(false, Ordering::SeqCst);
    let answer = host.add("a", "p1", &writer("a")).unwrap();
    assert!(!answer.contains("could not be removed"), "{answer}");
    assert_eq!(mount.embeddings.lock().unwrap().len(), 1);
    assert_eq!(exists(&mount.host(), "a", "p1").unwrap(), "true");
}

#[test]
fn collection_keeps_a_relisted_entry_when_using_the_published_list() {
    let (mount, host) = collection_fixture();
    mount.fail_delete.store(true, Ordering::SeqCst);
    assert!(host
        .remove("a", "p1", &writer("a"))
        .unwrap()
        .ends_with("1 stored entry could not be removed\n"));
    mount.fail_delete.store(false, Ordering::SeqCst);
    mount.collection_observed.lock().unwrap().clear();

    let answer = futures::executor::block_on(host.kernel.issue_with_context(
        member(Verb::Sink, "a", "p1"),
        &writer("a"),
        ikigai_core::IssueContext::new().with_memory_limit(1024 * 1024),
    ))
    .unwrap();
    assert!(!text(&answer).contains("could not be removed"));
    assert!(mount.collection_observed.lock().unwrap().is_empty());
    assert_eq!(mount.embeddings.lock().unwrap().len(), 1);
    assert_eq!(exists(&mount.host(), "a", "p1").unwrap(), "true");
}

#[test]
fn retryable_member_list_reads_retry_once_without_rebuild_advice() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.add("a", "p1", &writer("a")).unwrap();
    mount.reads.lock().unwrap().clear();
    *mount.retry_list_reads.lock().unwrap() = 1;
    assert_eq!(exists(&mount.host(), "a", "p1").unwrap(), "true");
    assert_eq!(mount.reads.lock().unwrap().as_slice(), ["a", "a"]);

    mount.reads.lock().unwrap().clear();
    *mount.retry_list_reads.lock().unwrap() = 2;
    assert!(
        matches!(describe(&mount.host(), "a"), Err(Error::Conflict(why))
            if why == "the stored state of index `a` changed while it was being read; retry the request")
    );
    assert_eq!(mount.reads.lock().unwrap().as_slice(), ["a", "a"]);
}

#[test]
fn a_rebuild_reports_multiple_failed_collection_deletes() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.put_passage("p2", P2);
    host.add("a", "p1", &writer("a")).unwrap();
    host.add("a", "p2", &writer("a")).unwrap();
    host.set_digest(OTHER_DIGEST);
    mount.fail_delete.store(true, Ordering::SeqCst);
    assert_eq!(
        host.rebuild("a", &writer("a")).unwrap(),
        format!("rebuilt index a: 2 members, model m digest {OTHER_DIGEST}\n2 stored entries could not be removed\n")
    );
    assert_eq!(mount.embeddings.lock().unwrap().len(), 4);
    assert_eq!(exists(&host, "a", "p1").unwrap(), "true");
}

#[test]
fn a_member_list_validates_index_model_digest_and_hashes() {
    use serde_json::json;
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.add("a", "p1", &writer("a")).unwrap();
    let good = stored_json(&mount.bytes("a"));
    for (key, value) in [
        ("index", json!("b")),
        ("model", json!("bad model")),
        ("digest", json!("x".repeat(256))),
        ("digest", json!(null)),
        ("members", json!({passage("p1"): "not-a-hash"})),
    ] {
        let mut bad = good.clone();
        bad[key] = value;
        // No checksum failure should mask the structural check.
        mount.replace("a", versioned_json("ikigai-vector-state 1", &bad));
        let restart = mount.host();
        let why = describe(&restart, "a").unwrap_err().to_string();
        assert!(
            why.contains("cannot be read") && why.contains("rebuild"),
            "{key}: {why}"
        );
        assert_eq!(mount.entry_reads.load(Ordering::SeqCst), 0, "{key}");
    }
}

#[test]
fn a_listed_entry_validates_its_name_vector_and_read_bound() {
    use serde_json::json;
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.add("a", "p1", &writer("a")).unwrap();
    let key = mount
        .embeddings
        .lock()
        .unwrap()
        .keys()
        .next()
        .unwrap()
        .clone();
    let good = stored_json(&mount.embeddings.lock().unwrap()[&key].bytes);
    for (field, value) in [
        ("index", json!("b")),
        ("digest", json!(OTHER_DIGEST)),
        ("hash", json!("f".repeat(64))),
        ("vector", json!([1.0, 0.0, 0.0])),
        ("vector", json!([2.0, 0.0, 0.0, 0.0])),
    ] {
        let mut bad = good.clone();
        bad[field] = value;
        let bytes = versioned_json("ikigai-vector-embedding 1", &bad);
        mount
            .embeddings
            .lock()
            .unwrap()
            .insert(key.clone(), file(bytes));
        let why = describe(&mount.host(), "a").unwrap_err().to_string();
        assert!(
            why.contains("cannot be read") && why.contains("rebuild"),
            "{field}: {why}"
        );
    }

    // Valid JSON and a fresh checksum, but whitespace pushes the entry past its bound.
    let mut body = serde_json::to_vec(&good).unwrap();
    body.resize(2048, b' ');
    let bytes = versioned_body("ikigai-vector-embedding 1", &body);
    mount.embeddings.lock().unwrap().insert(key, file(bytes));
    assert!(describe(&mount.host(), "a")
        .unwrap_err()
        .to_string()
        .contains("cannot be read"));
}

#[test]
fn unsupported_versions_name_the_file_and_version() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.add("a", "p1", &writer("a")).unwrap();
    let list = mount.bytes("a");
    mount.replace(
        "a",
        versioned_json("ikigai-vector-state 2", &stored_json(&list)),
    );
    let why = describe(&mount.host(), "a").unwrap_err().to_string();
    assert!(
        why.contains("the member list of index `a` uses unsupported format version 2; only version 1 is supported; rebuild it with `sink urn:vector:index:name:a` to replace it"),
        "{why}"
    );
    mount.replace("a", list);
    let mut entries = mount.embeddings.lock().unwrap();
    let entry = entries.values_mut().next().unwrap();
    *entry = file(versioned_json(
        "ikigai-vector-embedding 2",
        &stored_json(&entry.bytes),
    ));
    drop(entries);
    let why = describe(&mount.host(), "a").unwrap_err().to_string();
    assert!(
        why.contains("the stored embedding of index `a` uses unsupported format version 2; only version 1 is supported; rebuild it with `sink urn:vector:index:name:a` to replace it"),
        "{why}"
    );
}

#[test]
fn persisted_add_refuses_changed_dimensions_but_updates_max_k() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.add("a", "p1", &writer("a")).unwrap();
    let restart = mount.host();
    restart.put_passage("p2", P2);
    restart.declare(
        "a",
        &declaration("flat", Some(3)).replace("dimensions 4", "dimensions 3"),
    );
    assert!(
        matches!(restart.add("a", "p2", &writer("a")), Err(Error::Conflict(why))
        if why.contains("3 dimensions") && why.contains("4 dimensions") && why.contains("rebuild"))
    );
    assert_eq!(restart.embeds.load(Ordering::SeqCst), 0);
    restart.declare("a", &declaration("flat", Some(1)));
    restart.add("a", "p2", &writer("a")).unwrap();
    assert!(describe(&mount.host(), "a")
        .unwrap()
        .contains("\nk at most 1\n"));
}

#[test]
fn add_checks_embedded_digest_against_the_mount_and_the_held_digest() {
    let mount = Mount::default();
    *mount.digest_override.lock().unwrap() = Some(DIGEST.into());
    let host = mount.host();
    host.set_digest(OTHER_DIGEST);
    host.put_passage("p1", P1);
    assert!(
        matches!(host.add("a", "p1", &writer("a")), Err(Error::Conflict(why))
        if why.contains(&format!("current digest is {DIGEST}")) && why.contains(OTHER_DIGEST))
    );
    assert!(mount.files.lock().unwrap().is_empty());

    host.set_digest(DIGEST);
    host.add("a", "p1", &writer("a")).unwrap();
    let restart = mount.host();
    restart.set_digest(OTHER_DIGEST);
    restart.put_passage("p2", P2);
    assert!(
        matches!(restart.add("a", "p2", &writer("a")), Err(Error::Conflict(why))
        if why.contains(&format!("the embedding came from digest {OTHER_DIGEST}")) && why.contains(DIGEST))
    );
}

#[test]
fn rebuild_refuses_an_embedder_digest_different_from_the_mount() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.add("a", "p1", &writer("a")).unwrap();
    let original = mount.bytes("a");
    *mount.digest_override.lock().unwrap() = Some(DIGEST.into());
    let restart = mount.host();
    restart.put_passage("p1", P1);
    restart.set_digest(OTHER_DIGEST);
    assert!(
        matches!(restart.rebuild("a", &writer("a")), Err(Error::Conflict(why))
        if why.contains(&format!("current digest is {DIGEST}")) && why.contains(OTHER_DIGEST))
    );
    assert_eq!(mount.bytes("a"), original);
    assert_eq!(mount.embeddings.lock().unwrap().len(), 1);
}

#[test]
fn persisted_add_hydrates_old_entries_before_publishing_new_members() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.add("a", "p1", &writer("a")).unwrap();
    let restart = mount.host();
    restart.put_passage("p2", P2);
    let old = mount.bytes("a");
    mount.embeddings.lock().unwrap().clear();
    assert!(restart
        .add("a", "p2", &writer("a"))
        .unwrap_err()
        .to_string()
        .contains("rebuild"));
    assert_eq!(mount.bytes("a"), old);
    assert_eq!(restart.embeds.load(Ordering::SeqCst), 0);
}

#[test]
fn restart_reads_4995_members_at_the_largest_768_dimensional_entry_size() {
    use serde_json::json;

    let mount = Mount::default();
    let digest_hex: String = DIGEST.bytes().map(|b| format!("{b:02x}")).collect();
    let header = "ikigai-vector-embedding 1";
    let entry_size = 16 * 768 + 1024;
    let mut vector = vec![0; 768];
    vector[0] = 1;
    let mut members = BTreeMap::new();
    {
        let mut entries = mount.embeddings.lock().unwrap();
        for i in 0..4995 {
            let hash = format!("{i:064x}");
            let mut body = serde_json::to_vec(&json!({
                "index": "a", "digest": DIGEST, "hash": hash, "vector": vector
            }))
            .unwrap();
            body.resize(entry_size - header.len() - 66, b' ');
            let bytes = versioned_body(header, &body);
            assert_eq!(bytes.len(), entry_size);
            entries.insert(format!("a:{digest_hex}:{hash}"), file(bytes));
            let name = format!("urn:example:passage:{i:020}");
            assert_eq!(name.len(), 40);
            members.insert(name, hash);
        }
    }
    mount.replace(
        "a",
        versioned_json(
            "ikigai-vector-state 1",
            &json!({
                "index": "a", "model": "m", "provider": null, "dimensions": 768,
                "max_k": 5, "digest": DIGEST, "members": members
            }),
        ),
    );
    let restart = mount.host();
    assert!(describe(&restart, "a")
        .unwrap()
        .contains("\n4995 members\n"));
    assert_eq!(mount.entry_reads.load(Ordering::SeqCst), 4995);
    assert_eq!(restart.embeds.load(Ordering::SeqCst), 0);
}

#[test]
fn restart_bounds_the_combined_bytes_of_list_and_entries() {
    use serde_json::json;
    let mount = Mount::default();
    let digest_hex: String = DIGEST.bytes().map(|b| format!("{b:02x}")).collect();
    let mut members = BTreeMap::new();
    let mut vector = vec![0; 65536];
    vector[0] = 1;
    let mut entries = mount.embeddings.lock().unwrap();
    let header = "ikigai-vector-embedding 1";
    for i in 0..64 {
        let hash = format!("{i:064x}");
        let mut body = serde_json::to_vec(&json!({
            "index": "a", "digest": DIGEST, "hash": hash, "vector": vector
        }))
        .unwrap();
        // The entries alone fit. Adding the independently bounded list takes them over.
        body.resize(
            ikigai_vector::MAX_STATE_BYTES / 64 - 16 - header.len() - 66,
            b' ',
        );
        let bytes = versioned_body(header, &body);
        entries.insert(format!("a:{digest_hex}:{hash}"), file(bytes));
        members.insert(passage(&format!("p{i}")), hash);
    }
    drop(entries);
    mount.replace(
        "a",
        versioned_json(
            "ikigai-vector-state 1",
            &json!({
                "index": "a", "model": "m", "provider": null, "dimensions": 65536,
                "max_k": 5, "digest": DIGEST, "members": members
            }),
        ),
    );
    let host = mount.host();
    assert!(matches!(describe(&host, "a"), Err(Error::Endpoint(why))
        if why.contains("index `a`") && why.contains("exceeds 67108864 bytes")));
    assert_eq!(host.embeds.load(Ordering::SeqCst), 0);
}

#[test]
fn rebuild_checks_member_list_room_before_reading_passages() {
    use serde_json::json;
    let mount = Mount::default();
    let members: BTreeMap<_, _> = (0..3941)
        .map(|i| {
            (
                format!("urn:example:{i:04}:{}", "x".repeat(2031)),
                "0".repeat(64),
            )
        })
        .collect();
    let bytes = versioned_json(
        "ikigai-vector-state 1",
        &json!({
            "index": "a", "model": "m", "provider": null, "dimensions": 4,
            "max_k": 5, "digest": DIGEST, "members": members
        }),
    );
    assert!(bytes.len() < ikigai_vector::MAX_MEMBER_LIST_BYTES);
    mount.replace("a", bytes);
    let host = mount.host();
    assert!(
        matches!(host.rebuild("a", &writer("a")), Err(Error::Endpoint(why))
        if why.contains("member list of index `a` exceeds 8388608 bytes"))
    );
    assert_eq!(host.embeds.load(Ordering::SeqCst), 0);
    assert_eq!(mount.written.load(Ordering::SeqCst), 0);
}

#[test]
fn a_write_check_never_changes_state_even_when_the_mount_ignores_if_match() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.add("a", "p1", &writer("a")).unwrap();
    let original = mount.bytes("a");
    let restart = mount.host();
    restart.put_passage("p1", P1);
    // Refuse the entry check, so the request stops after the state check.
    *mount.deny_entry_hash.lock().unwrap() = mount
        .embeddings
        .lock()
        .unwrap()
        .keys()
        .next()
        .map(|name| name.rsplit(':').next().unwrap().to_owned());
    mount.ignore_state_if_match.store(true, Ordering::SeqCst);
    assert!(matches!(
        restart.add("a", "p1", &writer("a")),
        Err(Error::Denied(_))
    ));
    assert_eq!(mount.bytes("a"), original);
    assert_eq!(restart.embeds.load(Ordering::SeqCst), 0);
}

#[test]
fn a_first_add_accepts_not_found_from_a_conditional_write_check() {
    let mount = Mount {
        missing_if_match_is_not_found: true,
        ..Mount::default()
    };
    let host = mount.host();
    host.put_passage("p1", P1);
    host.add("a", "p1", &writer("a")).unwrap();
    assert_eq!(exists(&mount.host(), "a", "p1").unwrap(), "true");
}

#[test]
fn a_rebuild_checks_the_state_sink_before_embedding() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.add("a", "p1", &writer("a")).unwrap();
    let original = mount.bytes("a");
    let restart = mount.host();
    restart.put_passage("p1", P1);
    mount.write_unavailable.store(true, Ordering::SeqCst);
    assert!(matches!(
        restart.rebuild("a", &writer("a")),
        Err(Error::Unavailable(_))
    ));
    assert_eq!(restart.embeds.load(Ordering::SeqCst), 0);
    assert_eq!(mount.bytes("a"), original);
}

#[test]
fn add_refuses_mount_quota_before_calling_the_model() {
    let mount = Mount::default();
    let host = mount.host();
    mount.over_budget.store(true, Ordering::SeqCst);
    host.put_passage("p1", P1);
    let error = host.add("a", "p1", &writer("a")).unwrap_err();
    assert!(matches!(error, Error::Endpoint(why)
        if why == "the storage quota for index `a` was exceeded; enlarge its state mount or use fewer members or lower-dimensional embeddings"));
    assert_eq!(host.embeds.load(Ordering::SeqCst), 0);
    assert!(mount.embeddings.lock().unwrap().is_empty());
}

#[test]
fn a_late_entry_sink_refusal_prevents_all_rebuild_embeddings() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.put_passage("p2", P2);
    host.add("a", "p1", &writer("a")).unwrap();
    host.add("a", "p2", &writer("a")).unwrap();
    let old = mount.bytes("a");
    let name = ikigai_vector::embedding_name("m", P2);
    *mount.deny_entry_hash.lock().unwrap() = Some(name.rsplit(':').next().unwrap().into());
    let restart = mount.host();
    restart.put_passage("p1", P1);
    restart.put_passage("p2", P2);
    assert!(matches!(
        restart.rebuild("a", &writer("a")),
        Err(Error::Denied(_))
    ));
    assert_eq!(restart.embeds.load(Ordering::SeqCst), 0);
    assert_eq!(mount.bytes("a"), old);
}

#[test]
fn rebuild_checks_all_passages_before_calling_the_model() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.put_passage("p2", P2);
    host.add("a", "p1", &writer("a")).unwrap();
    host.add("a", "p2", &writer("a")).unwrap();
    let restart = mount.host();
    restart.put_passage("p1", P1);
    assert!(
        matches!(restart.rebuild("a", &writer("a")), Err(Error::NotFound(why))
        if why.contains("urn:example:passage:p2") && why.contains("index `a`"))
    );
    assert_eq!(restart.embeds.load(Ordering::SeqCst), 0);
}

#[test]
fn rebuild_refuses_an_index_that_cannot_fit_before_embedding() {
    use serde_json::json;
    let mount = Mount::default();
    let host = mount.host();
    let mut members = BTreeMap::new();
    for i in 0..520 {
        let id = format!("p{i:03}");
        members.insert(passage(&id), format!("{i:064x}"));
        host.put_passage(&id, &format!("vec65536:{i}"));
    }
    mount.replace(
        "a",
        versioned_json(
            "ikigai-vector-state 1",
            &json!({
                "index": "a", "model": "m", "provider": null, "dimensions": 4,
                "max_k": 5, "digest": DIGEST, "members": members
            }),
        ),
    );
    host.declare(
        "a",
        &declaration("flat", Some(5)).replace("dimensions 4", "dimensions 65536"),
    );
    assert!(
        matches!(host.rebuild("a", &writer("a")), Err(Error::Endpoint(why))
        if why.contains("index `a` exceeds 67108864 bytes"))
    );
    assert_eq!(host.embeds.load(Ordering::SeqCst), 0);
    assert_eq!(mount.written.load(Ordering::SeqCst), 0);
}

#[test]
fn a_provider_name_is_validated_on_load_and_before_embedding() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.add("a", "p1", &writer("a")).unwrap();
    let mut body = stored_json(&mount.bytes("a"));
    body["provider"] = serde_json::json!("invalid provider name");
    mount.replace("a", versioned_json("ikigai-vector-state 1", &body));
    assert!(describe(&mount.host(), "a")
        .unwrap_err()
        .to_string()
        .contains("cannot be read"));

    let mount = Mount::default();
    let host = mount.host();
    let decl = declaration("flat", Some(5)).replace(
        "vector:dimensions 4",
        "vector:provider \"invalid provider name\" ; vector:dimensions 4",
    );
    host.declare("a", &decl);
    host.put_passage("p1", P1);
    assert!(
        matches!(host.add("a", "p1", &writer("a")), Err(Error::Endpoint(why))
        if why == "the provider of index `a` is not a valid name; fix the declaration before rebuilding the index")
    );
    assert_eq!(host.embeds.load(Ordering::SeqCst), 0);
    assert!(mount.files.lock().unwrap().is_empty());
}

#[test]
fn the_turtle_index_description_says_the_index_is_persisted() {
    let mount = Mount::default();
    let host = mount.host();
    host.rebuild("a", &writer("a")).unwrap();
    let request = request(
        Verb::Source,
        "urn:vector:index:name:a",
        &[("as", "text/turtle")],
    );
    let repr = mount.host().issue(request, &reader("a")).unwrap();
    let predicate = format!("{}persisted", ikigai_vector::VOCABULARY_NAMESPACE);
    assert!(oxttl::TurtleParser::new()
        .for_slice(&repr.bytes)
        .map(Result::unwrap)
        .any(|triple| triple.predicate.as_str() == predicate
            && triple.object == oxrdf::Term::Literal(true.into())));
}

#[test]
fn late_write_failure_names_both_mounts_and_says_to_retry() {
    let mount = Mount::default();
    let host = mount.host();
    mount.fail_member_list.store(true, Ordering::SeqCst);
    host.put_passage("p1", P1);
    assert!(
        matches!(host.add("a", "p1", &writer("a")), Err(Error::Endpoint(why))
        if why == "the stored state of index `a` could not be written; restore write access to its state and stored-embedding mounts, then retry the write")
    );
}

#[test]
fn rebuild_does_not_embed_text_that_changes_after_preflight() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.add("a", "p1", &writer("a")).unwrap();
    let old = mount.bytes("a");
    let restart = mount.host();
    restart.put_passage("p1", P1);
    *restart.replace_passage_after_read.lock().unwrap() = Some(("p1".into(), P2.into()));
    assert!(
        matches!(restart.rebuild("a", &writer("a")), Err(Error::Conflict(why))
        if why == "passage urn:example:passage:p1 changed while rebuilding index `a`; sink it again")
    );
    assert_eq!(restart.embeds.load(Ordering::SeqCst), 0);
    assert_eq!(mount.bytes("a"), old);
}

#[test]
fn a_changed_digest_cannot_publish_to_targets_that_were_not_checked() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.set_digest(OTHER_DIGEST);
    let change = || {
        *mount.digest_sequence.lock().unwrap() = [DIGEST.into(), OTHER_DIGEST.into()].into();
    };
    let verify = |answer: Result<String, Error>| {
        assert!(
            matches!(answer, Err(Error::Conflict(why)) if why == format!(
                "the model digest of index `a` changed from {DIGEST} to {OTHER_DIGEST} after storage write checks; sink it again"
            ))
        );
    };
    change();
    verify(host.add("a", "p1", &writer("a")));
    assert!(mount.files.lock().unwrap().is_empty());
    assert!(mount.embeddings.lock().unwrap().is_empty());

    host.set_digest(DIGEST);
    host.add("a", "p1", &writer("a")).unwrap();
    let old = mount.bytes("a");
    host.set_digest(OTHER_DIGEST);
    change();
    verify(host.rebuild("a", &writer("a")));
    assert_eq!(mount.bytes("a"), old);
    assert_eq!(mount.embeddings.lock().unwrap().len(), 1);
}

#[test]
fn a_temporarily_unavailable_write_mount_says_to_retry_before_embedding() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    mount.write_unavailable.store(true, Ordering::SeqCst);
    assert!(
        matches!(host.add("a", "p1", &writer("a")), Err(Error::Unavailable(why))
        if why == "the state or stored-embedding mount of index `a` is temporarily unavailable; retry the write")
    );
    assert_eq!(host.embeds.load(Ordering::SeqCst), 0);
}

#[test]
fn collection_counts_member_list_reads_on_cached_and_uncached_mounts() {
    for uncacheable in [false, true] {
        let mount = Mount {
            typed_state: uncacheable,
            ..Mount::default()
        };
        let host = mount.host();
        let passages = [("p1", P1), ("p2", P2), ("p3", "vec:0,0,1,0")];
        for (id, text) in passages {
            host.put_passage(id, text);
            host.add("a", id, &writer("a")).unwrap();
        }
        let restart = mount.host();
        restart.set_digest(OTHER_DIGEST);
        for (id, text) in passages {
            restart.put_passage(id, text);
        }
        mount.reads.lock().unwrap().clear();
        restart.rebuild("a", &writer("a")).unwrap();
        // One Source before publication, then one for the whole collection batch.
        assert_eq!(mount.reads.lock().unwrap().as_slice(), ["a", "a"]);
        assert_eq!(mount.embeddings.lock().unwrap().len(), 3);
    }
}

#[test]
fn collection_retries_are_bounded_and_notice_counts_all_waiting() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.add("a", "p1", &writer("a")).unwrap();
    mount.fail_delete.store(true, Ordering::SeqCst);
    for i in 1..=40 {
        host.put_passage("p1", &format!("vec:1,{i},0,0"));
        let answer = host.add("a", "p1", &writer("a")).unwrap();
        let count = i.min(32);
        let noun = if count == 1 { "entry" } else { "entries" };
        let overflow = if i > 32 {
            "; more entries remain on the mount without a retry"
        } else {
            ""
        };
        assert!(
            answer.ends_with(&format!(
                "{count} stored {noun} could not be removed{overflow}\n"
            )),
            "{answer}"
        );
    }
    mount.fail_delete.store(false, Ordering::SeqCst);
    host.put_passage("p1", "vec:0,0,0,1");
    let answer = host.add("a", "p1", &writer("a")).unwrap();
    assert!(!answer.contains("could not be removed"), "{answer}");
    assert_eq!(mount.embeddings.lock().unwrap().len(), 9);
}

#[test]
fn a_digest_rebuild_retries_the_first_32_failed_names_in_order() {
    let mount = Mount::default();
    let host = mount.host();
    for i in 0..100 {
        let id = format!("p{i:03}");
        host.put_passage(&id, &format!("vec:1,{i},0,0"));
        host.add("a", &id, &writer("a")).unwrap();
    }
    let old: Vec<_> = mount.embeddings.lock().unwrap().keys().cloned().collect();
    assert_eq!(old.len(), 100);
    mount.fail_delete.store(true, Ordering::SeqCst);
    host.set_digest(OTHER_DIGEST);
    let answer = host.rebuild("a", &writer("a")).unwrap();
    assert!(answer.ends_with("32 stored entries could not be removed; more entries remain on the mount without a retry\n"), "{answer}");
    assert_eq!(mount.embeddings.lock().unwrap().len(), 200);

    mount.fail_delete.store(false, Ordering::SeqCst);
    assert!(!host
        .rebuild("a", &writer("a"))
        .unwrap()
        .contains("could not be removed"));
    let entries = mount.embeddings.lock().unwrap();
    assert_eq!(entries.len(), 168);
    let remaining: Vec<_> = old
        .iter()
        .filter(|name| entries.contains_key(*name))
        .collect();
    assert_eq!(remaining, old[32..].iter().collect::<Vec<_>>());
}

fn collection_fixture() -> (Mount, Host) {
    let mount = Mount {
        typed_state: true,
        ..Mount::default()
    };
    let host = mount.host();
    host.put_passage("p1", P1);
    host.add("a", "p1", &writer("a")).unwrap();
    mount.published.store(false, Ordering::SeqCst);
    mount.collection_observed.lock().unwrap().clear();
    (mount, host)
}

#[test]
fn collection_reads_with_bounded_memory_and_no_retries() {
    let (mount, mut host) = collection_fixture();
    let dummy = ikigai_core::Kernel::new(Arc::new(EndpointSpace::new()));
    host.kernel = std::mem::replace(&mut host.kernel, dummy).with_retry_budget(3, 3);
    futures::executor::block_on(host.kernel.issue_with_context(
        member(Verb::Delete, "a", "p1"),
        &writer("a"),
        ikigai_core::IssueContext::new().with_retry_limit(3),
    ))
    .unwrap();
    let observed = mount.collection_observed.lock().unwrap();
    assert_eq!(observed.len(), 1);
    assert!(observed[0].0 <= ikigai_vector::MAX_MEMBER_LIST_BYTES as u64);
    assert_eq!(observed[0].1, 0);
}

#[test]
fn collection_keeps_every_candidate_when_the_list_is_unreadable_or_corrupt() {
    for reply in [
        Err(Error::Endpoint("read failed".into())),
        Ok(file(b"corrupt".to_vec())),
    ] {
        let (mount, host) = collection_fixture();
        *mount.collection_reply.lock().unwrap() = Some(reply);
        let answer = host.remove("a", "p1", &writer("a")).unwrap();
        assert!(
            answer.contains("1 stored entry could not be removed"),
            "{answer}"
        );
        assert_eq!(mount.embeddings.lock().unwrap().len(), 1);
    }
}

#[test]
fn collection_rejects_a_list_over_its_limit_even_if_it_decodes() {
    let (mount, host) = collection_fixture();
    // Whitespace after a valid JSON body preserves its checksum only when included in it.
    let mut body = serde_json::to_vec(&serde_json::Value::Null).unwrap();
    body.resize(ikigai_vector::MAX_MEMBER_LIST_BYTES, b' ');
    *mount.collection_reply.lock().unwrap() =
        Some(Ok(file(versioned_body("ikigai-vector-state 1", &body))));
    let answer = host.remove("a", "p1", &writer("a")).unwrap();
    assert!(
        answer.contains("1 stored entry could not be removed"),
        "{answer}"
    );
    assert_eq!(mount.embeddings.lock().unwrap().len(), 1);
}

#[test]
fn collection_treats_a_missing_entry_as_removed() {
    let (mount, host) = collection_fixture();
    mount.delete_not_found.store(true, Ordering::SeqCst);
    let answer = host.remove("a", "p1", &writer("a")).unwrap();
    assert!(!answer.contains("could not be removed"), "{answer}");
    assert!(mount.embeddings.lock().unwrap().is_empty());
}

#[test]
fn bodyless_check_sends_if_match_and_refuses_a_mount_that_accepts_it() {
    let mount = Mount::default();
    let host = mount.host();
    host.put_passage("p1", P1);
    host.add("a", "p1", &writer("a")).unwrap();
    assert!(!mount.bytes("a").is_empty());
    let restart = mount.host();
    restart.put_passage("p1", P1);
    mount.absent_body_conditions.lock().unwrap().clear();
    mount.accept_empty_body.store(true, Ordering::SeqCst);
    mount.ignore_state_if_match.store(true, Ordering::SeqCst);
    let why = restart
        .add("a", "p1", &writer("a"))
        .unwrap_err()
        .to_string();
    assert!(why.contains("could not be written"), "{why}");
    assert_eq!(restart.embeds.load(Ordering::SeqCst), 0);
    assert_eq!(
        mount.absent_body_conditions.lock().unwrap().as_slice(),
        [true]
    );
    assert!(mount.bytes("a").is_empty());
}
