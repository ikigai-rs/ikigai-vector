//! The persistence mounts over the real `ikigai-fs` (ledger #4801): the state, stored-embedding
//! and model-digest names are bound by a host to files in a jailed root, written with its
//! conditional, staged-and-renamed `Sink`. The test host, not the library, opens the directory.
mod common;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use std::time::Instant;

use common::*;
use ikigai_core::{
    ArgSpec, Bindings, Body, Capability, Description, Endpoint, EndpointSpace, Error, FnEndpoint,
    Grammar, Invocation, Iri, ReprType, Representation, UriTemplate, Verb,
};
use ikigai_vector::{
    read_index_scope, write_index_scope, Vectors, MODEL_DIGEST_TEMPLATE, STATE_PREFIX,
    STORED_EMBEDDING_PREFIX,
};

const P1: &str = "vec:1,0,0,0";
const P2: &str = "vec:0,1,0,0";

/// `urn:vector:state:index:{n}` → `state/{n}.v1` and
/// `urn:vector:stored-embedding:index:{n}:digest:{d}:hash:{h}` → `embedding/{n}/{d}/{h}.v1`.
struct Files;

impl Grammar for Files {
    fn match_iri(&self, iri: &Iri) -> Option<Bindings> {
        let iri = iri.as_str();
        let path = if let Some(n) = iri.strip_prefix(STATE_PREFIX) {
            format!("state/{n}.v1")
        } else {
            let rest = iri.strip_prefix(STORED_EMBEDDING_PREFIX)?;
            let (n, rest) = rest.split_once(":digest:")?;
            let (d, h) = rest.split_once(":hash:")?;
            format!("embedding/{n}/{d}/{h}.v1")
        };
        let mut bindings = Bindings::new();
        bindings.insert("path", path);
        Some(bindings)
    }

    fn pattern(&self) -> String {
        "urn:vector:{state|stored-embedding}:index:{n}…".to_string()
    }
}

fn root(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ikigai-vector-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct CountingFiles {
    inner: ikigai_fs::FileEndpoint,
    entry_reads: Arc<AtomicUsize>,
    delete: Option<DeleteDuringRead>,
}

struct DeleteDuringRead {
    after: usize,
    writer: Host,
    member: String,
}

impl CountingFiles {
    async fn record(&self, inv: &Invocation<'_>) {
        if inv.request.verb == Verb::Source
            && inv
                .request
                .target
                .as_str()
                .starts_with(STORED_EMBEDDING_PREFIX)
        {
            let reads = self.entry_reads.fetch_add(1, Ordering::SeqCst) + 1;
            if let Some(delete) = self.delete.as_ref().filter(|delete| delete.after == reads) {
                let answer = delete
                    .writer
                    .kernel
                    .issue(member(Verb::Delete, "a", &delete.member), &fs_writer("a"))
                    .await
                    .unwrap();
                assert!(!text(&answer).contains("could not be removed"));
            }
        }
    }
}

#[async_trait]
impl Endpoint for CountingFiles {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation, Error> {
        self.record(inv).await;
        self.inner.invoke(inv).await
    }

    async fn invoke_body(&self, inv: &Invocation<'_>) -> Result<Representation<Body>, Error> {
        self.record(inv).await;
        self.inner.invoke_body(inv).await
    }

    fn describe(&self) -> Description {
        self.inner.describe()
    }
}

fn host(root: &Path) -> Host {
    mount_host(root, None, None)
}

fn counting_host(root: &Path, entry_reads: Arc<AtomicUsize>) -> Host {
    mount_host(root, Some(entry_reads), None)
}

fn mount_host(
    root: &Path,
    entry_reads: Option<Arc<AtomicUsize>>,
    delete: Option<DeleteDuringRead>,
) -> Host {
    let root = root.to_path_buf();
    Host::with_mounts(Vectors::new().with_persistence(), "flat", move |digest| {
        let active_digest = FnEndpoint::new("model-digest", move |inv| {
            let n = inv.bindings.get("n").unwrap();
            if !inv.capability.allows(&read_index_scope(n))
                && !inv.capability.allows(&write_index_scope(n))
            {
                return Err(Error::Denied("this caller cannot read the digest".into()));
            }
            Ok(Representation::new(
                ReprType::new("text/plain"),
                digest.lock().unwrap().as_bytes().to_vec(),
            )
            .depends_on(INSTALLED))
        })
        .with_description(
            Description::new("model-digest")
                .verb(Verb::Source)
                .input(ArgSpec::new("n").class(XSD_STRING).binding())
                .input(ArgSpec::new("model").class(XSD_STRING))
                .input(ArgSpec::new("provider").class(XSD_STRING).optional())
                .output("text/plain"),
        );
        let space = EndpointSpace::new().bind(
            UriTemplate::parse(MODEL_DIGEST_TEMPLATE).unwrap(),
            active_digest,
        );
        let files = ikigai_fs::FileEndpoint::new(root);
        if let Some(entry_reads) = entry_reads {
            space.bind(
                Files,
                CountingFiles {
                    inner: files,
                    entry_reads,
                    delete,
                },
            )
        } else {
            space.bind(Files, files)
        }
    })
}

/// The index grants and the file grants the real mount judges by path.
fn fs_writer(n: &str) -> Capability {
    fs_writer_with_delete(n, true)
}

fn fs_writer_with_delete(n: &str, delete: bool) -> Capability {
    let base = [
        write_index_scope(n),
        FS.to_string(),
        "urn:cap:fs:read:state".to_string(),
        "urn:cap:fs:read:embedding".to_string(),
        "urn:cap:fs:write:state".to_string(),
        "urn:cap:fs:write:embedding".to_string(),
    ];
    Capability::scoped(
        base.into_iter()
            .chain(delete.then(|| "urn:cap:fs:delete:embedding".to_string())),
    )
}

fn fs_reader(n: &str) -> Capability {
    Capability::scoped([
        read_index_scope(n),
        "urn:cap:fs:read:state".to_string(),
        "urn:cap:fs:read:embedding".to_string(),
    ])
}

fn exists(host: &Host, n: &str, p: &str) -> String {
    text(
        &host
            .issue(member(Verb::Exists, n, p), &fs_reader(n))
            .unwrap(),
    )
}

fn describe(host: &Host, n: &str) -> Result<String, Error> {
    host.issue(
        request(Verb::Source, &format!("urn:vector:index:name:{n}"), &[]),
        &fs_reader(n),
    )
    .map(|r| text(&r))
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push(path);
            }
        }
    }
    out
}

#[test]
fn a_restart_over_ikigai_fs_answers_without_the_model() {
    let dir = root("restart");
    let first = host(&dir);
    first.put_passage("p1", P1);
    first.put_passage("p2", P2);
    first.add("a", "p1", &fs_writer("a")).unwrap();
    first.add("a", "p2", &fs_writer("a")).unwrap();

    let state = std::fs::read_to_string(dir.join("state/a.v1")).unwrap();
    assert!(state.lines().next().unwrap().contains('1'), "{state}");
    assert!(!state.contains(P1) && !state.contains(P2));
    for file in files_under(&dir) {
        let body = std::fs::read_to_string(&file).unwrap();
        assert!(!body.contains(P1) && !body.contains(P2), "{file:?}");
    }

    let restart = host(&dir);
    assert_eq!(exists(&restart, "a", "p1"), "true");
    assert!(restart
        .nearest("a", "vec:1,0,0,0.1", "1", None, &fs_reader("a"))
        .is_ok());
    assert!(describe(&restart, "a").is_ok());
    // The query is embedded; no stored passage is.
    assert_eq!(
        restart.embedded.lock().unwrap().as_slice(),
        ["vec:1,0,0,0.1"]
    );

    assert_eq!(files_under(&dir.join("embedding")).len(), 2);
    restart.remove("a", "p1", &fs_writer("a")).unwrap();
    assert_eq!(exists(&host(&dir), "a", "p1"), "false");
    // The module removed the entry it stopped using.
    assert_eq!(files_under(&dir.join("embedding")).len(), 1);
    assert_eq!(exists(&host(&dir), "a", "p2"), "true");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_second_add_over_ikigai_fs_reads_no_stored_entries() {
    let dir = root("typed-cache");
    let entry_reads = Arc::new(AtomicUsize::new(0));
    let host = counting_host(&dir, entry_reads.clone());
    host.put_passage("p1", P1);
    host.put_passage("p2", P2);
    host.add("a", "p1", &fs_writer("a")).unwrap();
    host.add("a", "p2", &fs_writer("a")).unwrap();
    assert_eq!(entry_reads.load(Ordering::SeqCst), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_add_over_ikigai_fs_reuses_the_stored_entry_and_a_rebuild_replaces_it() {
    let dir = root("reuse");
    let first = host(&dir);
    first.put_passage("p1", P1);
    first.add("a", "p1", &fs_writer("a")).unwrap();
    let entry = files_under(&dir.join("embedding"))
        .into_iter()
        .next()
        .unwrap();
    let before = std::fs::read(&entry).unwrap();
    let mut different = stored_json(&before);
    different["vector"] = serde_json::json!([0.0, 1.0, 0.0, 0.0]);
    let different = versioned_json("ikigai-vector-embedding 1", &different);
    let removal = first
        .remove("a", "p1", &fs_writer_with_delete("a", false))
        .unwrap();
    assert!(removal.ends_with("1 stored entry could not be removed\n"));
    std::fs::write(&entry, &different).unwrap();

    let second = host(&dir);
    second.put_passage("p1", P1);
    second.add("a", "p1", &fs_writer("a")).unwrap();
    assert_eq!(std::fs::read(&entry).unwrap(), different);
    assert!(second
        .nearest("a", P2, "1", None, &fs_reader("a"))
        .unwrap()
        .contains("score 1.000000"));

    let third = host(&dir);
    third.put_passage("p1", P1);
    third.rebuild("a", &fs_writer("a")).unwrap();
    assert_eq!(std::fs::read(&entry).unwrap(), before);
    let restarted = host(&dir);
    assert!(restarted
        .nearest("a", P2, "1", None, &fs_reader("a"))
        .unwrap()
        .contains("score 0.000000"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_truncated_state_file_over_ikigai_fs_refuses_and_names_the_rebuild() {
    let dir = root("truncated");
    let first = host(&dir);
    first.put_passage("p1", P1);
    first.add("a", "p1", &fs_writer("a")).unwrap();
    let path = dir.join("state/a.v1");
    let bytes = std::fs::read(&path).unwrap();
    std::fs::write(&path, &bytes[..bytes.len() / 2]).unwrap();
    let why = describe(&host(&dir), "a").unwrap_err().to_string();
    assert!(why.contains("`a`") && why.contains("rebuild"), "{why}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 5,000 passages of 768 dimensions over the real file module, with a restart, a delete and a
/// same-digest and digest-changing rebuilds. Ignored by default because it rewrites and syncs
/// the member list on every add. Run it with `cargo test --test fs_mount -- --ignored --nocapture`.
#[test]
#[ignore = "large filesystem timing run; run with --ignored"]
fn five_thousand_768_dimensional_members_over_ikigai_fs() {
    many_768_dimensional_members_over_ikigai_fs(
        std::env::var("VECTOR_FS_MEMBERS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(5000),
    );
}

/// The same run with 200 members, which CI runs.
#[test]
fn two_hundred_768_dimensional_members_over_ikigai_fs() {
    many_768_dimensional_members_over_ikigai_fs(200);
}

fn many_768_dimensional_members_over_ikigai_fs(count: usize) {
    let dir = root(&format!("members-{count}"));
    let first = host(&dir);
    let declaration = declaration("flat", Some(5)).replace("dimensions 4", "dimensions 768");
    first.declare("a", &declaration);
    let started = Instant::now();
    for i in 0..count {
        let id = format!("p{i:04}");
        first.put_passage(&id, &format!("vec768:{i}"));
        let add_started = Instant::now();
        first.add("a", &id, &fs_writer("a")).unwrap();
        if matches!(i + 1, 100 | 2000) {
            eprintln!("add at {} members: {:?}", i + 1, add_started.elapsed());
        }
    }
    let adds = started.elapsed();
    let state = std::fs::metadata(dir.join("state/a.v1")).unwrap().len();
    let stored: u64 = files_under(&dir)
        .iter()
        .map(|f| std::fs::metadata(f).unwrap().len())
        .sum();

    let restart = host(&dir);
    restart.declare("a", &declaration);
    let started = Instant::now();
    restart
        .nearest("a", "vec768:0", "1", None, &fs_reader("a"))
        .unwrap();
    let first_nearest = started.elapsed();
    // The query's text is a stored passage's, so its stored vector answers: no model call.
    assert_eq!(restart.embeds.load(Ordering::SeqCst), 0);

    let started = Instant::now();
    restart.remove("a", "p0000", &fs_writer("a")).unwrap();
    let delete = started.elapsed();
    let after_delete = host(&dir);
    after_delete.declare("a", &declaration);
    assert_eq!(exists(&after_delete, "a", "p0000"), "false");
    assert_eq!(exists(&after_delete, "a", "p0001"), "true");

    for i in 1..count {
        after_delete.put_passage(&format!("p{i:04}"), &format!("vec768:{i}"));
    }
    let started = Instant::now();
    after_delete.rebuild("a", &fs_writer("a")).unwrap();
    let rebuild = started.elapsed();
    let again = host(&dir);
    again.declare("a", &declaration);
    assert_eq!(exists(&again, "a", "p0001"), "true");
    assert_eq!(exists(&again, "a", "p0000"), "false");

    eprintln!(
        "{count} members over ikigai-fs: adds {adds:?}; member list {state} bytes; \
         all files {stored} bytes; first nearest after restart {first_nearest:?}; \
         delete {delete:?}; rebuild {rebuild:?}"
    );
    if count >= 5000 {
        after_delete.put_passage("p0000", "vec768:0");
        after_delete.add("a", "p0000", &fs_writer("a")).unwrap();
        after_delete.set_digest(OTHER_DIGEST);
        let started = Instant::now();
        let answer = after_delete.rebuild("a", &fs_writer("a")).unwrap();
        let elapsed = started.elapsed();
        let leftovers = files_under(&dir.join("embedding/a"))
            .into_iter()
            .filter(|path| !path.parent().unwrap().ends_with(digest_hex(OTHER_DIGEST)))
            .count();
        eprintln!("digest-change rebuild: {count} members, {leftovers} leftovers, {elapsed:?}");
        assert!(!answer.contains("could not be removed"), "{answer}");
        assert_eq!(leftovers, 0);
        assert_eq!(files_under(&dir.join("embedding/a")).len(), count);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn missing_filesystem_write_grants_refuse_before_embedding() {
    let dir = root("no-write");
    let h = host(&dir);
    h.put_passage("p1", P1);
    for grant in ["urn:cap:fs:write:state", "urn:cap:fs:write:embedding"] {
        let writer = Capability::scoped([
            write_index_scope("a"),
            FS.to_string(),
            "urn:cap:fs:read:state".into(),
            "urn:cap:fs:read:embedding".into(),
            grant.into(),
        ]);
        assert!(matches!(h.add("a", "p1", &writer), Err(Error::Denied(_))));
        assert_eq!(h.embeds.load(Ordering::SeqCst), 0, "only {grant} granted");
    }
    assert!(files_under(&dir).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn collection_leaves_no_old_entries_after_a_thousand_member_digest_change_and_deletes() {
    let dir = root("collection-at-scale");
    let first = host(&dir);
    for i in 0..1000 {
        let id = format!("p{i:04}");
        first.put_passage(&id, &format!("vec:1,{i},0,0"));
        first.add("a", &id, &fs_writer("a")).unwrap();
    }
    first.set_digest(OTHER_DIGEST);
    let answer = first.rebuild("a", &fs_writer("a")).unwrap();
    assert!(!answer.contains("could not be removed"), "{answer}");
    assert_eq!(files_under(&dir.join("embedding")).len(), 1000);
    assert!(files_under(&dir.join("embedding/a").join(digest_hex(DIGEST))).is_empty());
    for i in 0..1000 {
        let answer = first
            .remove("a", &format!("p{i:04}"), &fs_writer("a"))
            .unwrap();
        assert!(!answer.contains("could not be removed"), "{answer}");
    }
    assert!(files_under(&dir.join("embedding")).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

fn digest_hex(digest: &str) -> String {
    digest.bytes().map(|byte| format!("{byte:02x}")).collect()
}

#[test]
#[ignore = "large real-filesystem budget regression"]
fn refresh_at_384_dimension_limit_after_restart_collects_old_entry() {
    refresh_with_charged_mount(9207, None);
}

#[test]
fn refresh_after_restart_with_a_tight_run_budget_collects_old_entry() {
    refresh_with_charged_mount(100, Some(730_000));
}

const QUERY: &str = "stored query";

fn fixture_hash(i: usize) -> String {
    use sha2::{Digest, Sha256};
    if i == 0 {
        format!("{:x}", Sha256::digest(QUERY))
    } else {
        format!("{i:064x}")
    }
}

fn seed_384(dir: &Path, count: usize) -> PathBuf {
    use serde_json::json;
    use std::collections::BTreeMap;
    let digest = digest_hex(DIGEST);
    let entry_dir = dir.join("embedding/a").join(&digest);
    std::fs::create_dir_all(&entry_dir).unwrap();
    std::fs::create_dir_all(dir.join("state")).unwrap();
    let mut members = BTreeMap::new();
    let mut vector = vec![0; 384];
    vector[0] = 1;
    for i in 0..count {
        let hash = fixture_hash(i);
        let mut body = serde_json::to_vec(
            &json!({"index":"a", "digest":DIGEST, "hash":hash, "vector":vector}),
        )
        .unwrap();
        body.resize(7168 - "ikigai-vector-embedding 1".len() - 66, b' ');
        std::fs::write(
            entry_dir.join(format!("{hash}.v1")),
            versioned_body("ikigai-vector-embedding 1", &body),
        )
        .unwrap();
        members.insert(passage(&format!("p{i:04}")), hash);
    }
    let state = versioned_json(
        "ikigai-vector-state 1",
        &json!({"index":"a", "model":"m", "provider":null, "dimensions":384, "max_k":5, "digest":DIGEST, "members":members}),
    );
    eprintln!(
        "{count} entries: {} stored bytes, {} list bytes",
        state.len() + count * 7168,
        state.len()
    );
    std::fs::write(dir.join("state/a.v1"), state).unwrap();
    entry_dir
}

fn declare_384(host: &Host) {
    host.declare(
        "a",
        &declaration("flat", Some(5)).replace("dimensions 4", "dimensions 384"),
    );
}

fn refresh_with_charged_mount(count: usize, budget: Option<u64>) {
    let dir = root(&format!("refresh-limit-{count}"));
    let entry_dir = seed_384(&dir, count);
    let restart = host(&dir);
    declare_384(&restart);
    restart.put_passage("p0000", &format!("vec:1,{}", vec!["0"; 383].join(",")));
    let answer = if let Some(budget) = budget {
        text(
            &futures::executor::block_on(restart.kernel.issue_with_context(
                member(Verb::Sink, "a", "p0000"),
                &fs_writer("a"),
                ikigai_core::IssueContext::new().with_memory_limit(budget),
            ))
            .unwrap(),
        )
    } else {
        restart.add("a", "p0000", &fs_writer("a")).unwrap()
    };
    assert!(!answer.contains("could not be removed"), "{answer}");
    assert!(!entry_dir.join(format!("{}.v1", fixture_hash(0))).exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn restarted_reader_reuses_entries_after_concurrent_delete_under_tight_budget() {
    race_after_restart(100, Some(730_000));
    // Even one full load plus the second list cannot fit as permanent draws.
    race_after_restart(100, Some(725_000));
}

#[test]
#[ignore = "9,207 members, 384 dimensions, 66,870,635 stored bytes over ikigai-fs"]
fn restarted_reader_reuses_entries_after_concurrent_delete_at_384_dimension_limit() {
    race_after_restart(9207, None);
}

fn nearest_with_budget(host: &Host, budget: Option<u64>) -> Result<String, Error> {
    let request = request(
        Verb::Source,
        "urn:vector:nearest:index:a",
        &[("text", QUERY), ("k", "1")],
    );
    let mut context = ikigai_core::IssueContext::new();
    if let Some(budget) = budget {
        context = context.with_memory_limit(budget);
    }
    futures::executor::block_on(
        host.kernel
            .issue_with_context(request, &fs_reader("a"), context),
    )
    .map(|answer| text(&answer))
}

fn race_after_restart(count: usize, budget: Option<u64>) {
    let started = Instant::now();
    let dir = root(&format!("read-race-{count}"));
    let entry_dir = seed_384(&dir, count);
    let writer = host(&dir);
    declare_384(&writer);
    nearest_with_budget(&writer, None).unwrap();

    let reads = Arc::new(AtomicUsize::new(0));
    let restart = mount_host(
        &dir,
        Some(reads.clone()),
        Some(DeleteDuringRead {
            after: count / 2,
            writer,
            member: format!("p{:04}", count - 1),
        }),
    );
    declare_384(&restart);
    let result = nearest_with_budget(&restart, budget);
    eprintln!(
        "race at {count} members: {:?}, {} entry reads, answer {result:?}",
        started.elapsed(),
        reads.load(Ordering::SeqCst)
    );
    assert!(!entry_dir
        .join(format!("{}.v1", fixture_hash(count - 1)))
        .exists());
    assert!(result.unwrap().contains(&passage("p0000")));
    assert_eq!(reads.load(Ordering::SeqCst), count);
    assert_eq!(restart.embeds.load(Ordering::SeqCst), 0);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn restarted_reader_names_the_run_byte_budget_and_says_to_ask_again() {
    let dir = root("read-budget");
    seed_384(&dir, 2);
    let restart = host(&dir);
    declare_384(&restart);
    // The smaller budget stops the member list, the larger stops the first embedding.
    for budget in [100, 1_000] {
        let why = nearest_with_budget(&restart, Some(budget)).unwrap_err();
        assert!(
            matches!(&why, Error::OverBudget { detail } if detail == "the run's byte budget stopped the read of stored state for index `a`; ask again"),
            "{why:?}"
        );
    }
    assert_eq!(restart.embeds.load(Ordering::SeqCst), 0);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn restarted_reader_names_the_missing_entry_under_tight_budget() {
    missing_after_restart(100, Some(730_000));
}

#[test]
#[ignore = "9,101-member real-filesystem missing-entry regression"]
fn restarted_reader_names_the_missing_entry_at_9101_members() {
    missing_after_restart(9101, None);
}

fn missing_after_restart(count: usize, budget: Option<u64>) {
    let dir = root(&format!("read-missing-{count}"));
    let entry_dir = seed_384(&dir, count);
    let hash = fixture_hash(count - 1);
    std::fs::remove_file(entry_dir.join(format!("{hash}.v1"))).unwrap();
    let restart = host(&dir);
    declare_384(&restart);
    let why = nearest_with_budget(&restart, budget).unwrap_err();
    assert!(
        matches!(why, Error::Endpoint(ref detail) if *detail == format!(
            "the stored state of index `a` cannot be read because stored embedding `{hash}` is missing; rebuild it with `sink urn:vector:index:name:a` to repair it"
        )),
        "{why:?}"
    );
    assert_eq!(restart.embeds.load(Ordering::SeqCst), 0);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn ikigai_fs_path_walk_retry_sentence_matches_the_compatibility_shim() {
    let output = std::process::Command::new(env!("CARGO"))
        .args(["metadata", "--offline", "--format-version=1"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let resolve = &metadata["resolve"];
    let root = resolve["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["id"] == resolve["root"])
        .unwrap();
    let resolved = root["deps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|dep| dep["name"] == "ikigai_fs")
        .expect("the test build resolves ikigai-fs");
    let package = metadata["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|package| package["id"] == resolved["pkg"])
        .unwrap();
    let manifest = package["manifest_path"].as_str().unwrap();
    let source =
        std::fs::read_to_string(Path::new(manifest).parent().unwrap().join("src/lib.rs")).unwrap();
    assert!(
        source.contains("`{iri}` changed on disk while the request was being served; retry"),
        "ikigai-fs {} changed its path-walk retry sentence; update retryable_read in src/persistence.rs and this test to match the mount's error",
        package["version"]
    );
}
