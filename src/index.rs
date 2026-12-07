//! The index (`urn:vector:index:name:{n}`), its members
//! (`urn:vector:member:index:{n}:passage:{p}`) and its change thread
//! (`urn:vector:change:index:{n}`).
//!
//! The index is an ATOM only because a backend is stateful; it is a cache, rebuilt from the
//! declaration, the member list and the embeddings. Its `source` describes it and never carries
//! a vector.

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use ikigai_core::{
    ActionSpec, ArgSpec, Description, Endpoint, Error, Invocation, ReprType, Representation,
    Result, Verb,
};
use oxrdf::{Literal, Triple};

use crate::declaration::{self, Declaration};
use crate::embedding::embed;
use crate::persistence::{self, Snapshot, State, Stored};
use crate::{
    announce, count, face, index_binding, iri, named, normalize, plain, read_index_scope, require,
    sha256_hex, term, turtle, write_index_scope, IndexState, Inner, CHANGE_ID, CHANGE_PREFIX,
    DECLARATION_PREFIX, FLAT, FS_READ, INDEX_ID, INDEX_PREFIX, MEMBER_ID, READ_INDEX, TEXT, TURTLE,
    WRITE_INDEX, XSD_ANY_URI, XSD_STRING,
};

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";

/// The thread every member change and rebuild of index `n` cuts.
pub(crate) fn change_thread(n: &str) -> String {
    format!("{CHANGE_PREFIX}{n}")
}

pub(crate) fn rebuild_hint(n: &str) -> String {
    format!("rebuild it with `sink {INDEX_PREFIX}{n}`")
}

/// The refusal when vectors from two model digests would meet.
pub(crate) fn digest_mismatch(n: &str, model: &str, held: &str, got: &str) -> Error {
    Error::Conflict(format!(
        "index `{n}` holds vectors from model {model} digest {held}, and the embedding came from \
         digest {got}; vectors from two digests are never compared, so {}",
        rebuild_hint(n)
    ))
}

fn index_n_binding() -> ArgSpec {
    ArgSpec::new("n")
        .summary("the index's name, declared at vector/index/{n}.ttl in the config home")
        .class(XSD_STRING)
        .binding()
}

/// The digest of a member list: the SHA-256 of each name followed by a newline, in byte order.
fn member_list_digest(passages: &[String]) -> String {
    let mut joined = String::new();
    for p in passages {
        joined.push_str(p);
        joined.push('\n');
    }
    format!("sha256:{}", sha256_hex(joined.as_bytes()))
}

/// Read and validate a passage through the kernel under the caller's capability.
async fn read_passage(
    inv: &Invocation<'_>,
    declaration: &Declaration,
    passage: &str,
) -> Result<String> {
    let n = &declaration.index;
    let repr = match inv.source(&iri(passage)?).await {
        Ok(repr) => repr,
        Err(Error::NotFound(why)) => {
            return Err(Error::NotFound(format!(
                "the passage {passage} is not there to add to index `{n}`: {why}"
            )))
        }
        Err(Error::Unresolved(_)) => {
            return Err(Error::NotFound(format!(
                "nothing serves the passage {passage} in this kernel, so index `{n}` cannot add it"
            )))
        }
        Err(e) => return Err(e),
    };
    let text = String::from_utf8(repr.bytes).map_err(|_| Error::InvalidArgument {
        name: "p".to_string(),
        detail: format!("the passage {passage} is not UTF-8 text, so it cannot be embedded"),
    })?;
    if text.trim().is_empty() {
        return Err(Error::InvalidArgument {
            name: "p".to_string(),
            detail: format!("the passage {passage} has no text to embed"),
        });
    }
    Ok(text)
}

/// Embed validated text. The caller keeps no passage text in the index or its backend.
async fn embed_passage(
    inv: &Invocation<'_>,
    declaration: &Declaration,
    passage: &str,
    text: &str,
) -> Result<(String, Vec<f32>)> {
    let n = &declaration.index;
    let embedded = embed(
        inv,
        &declaration.model,
        declaration.provider.as_deref(),
        text,
    )
    .await?;
    if embedded.vector.len() != declaration.dimensions {
        return Err(Error::Conflict(format!(
            "model {} answered {}, and the declaration of index `{n}` says {}; fix the \
             declaration or the model",
            declaration.model,
            count(embedded.vector.len(), "dimension", "dimensions"),
            count(declaration.dimensions, "dimension", "dimensions"),
        )));
    }
    let vector = normalize(&embedded.vector).map_err(|why| {
        Error::Endpoint(format!(
            "model {} embedded the passage {passage}, and {why}",
            declaration.model
        ))
    })?;
    Ok((embedded.digest, vector))
}

/// The refusal when the declaration no longer builds the vectors the index holds.
fn declaration_changed(n: &str, held: &Declaration, now: &Declaration) -> Error {
    Error::Conflict(format!(
        "the declaration of index `{n}` now builds {} vectors of model {} with {}, and the index \
         holds {} vectors of model {} with {}; {}",
        now.backend,
        now.model,
        count(now.dimensions, "dimension", "dimensions"),
        held.backend,
        held.model,
        count(held.dimensions, "dimension", "dimensions"),
        rebuild_hint(n)
    ))
}

fn require_checked_digest(n: &str, checked: &str, actual: &str) -> Result<()> {
    if checked != actual {
        return Err(Error::Conflict(format!(
            "the model digest of index `{n}` changed from {checked} to {actual} after storage write checks; sink it again"
        )));
    }
    Ok(())
}

fn collection_notice(collection: persistence::CollectionOutcome) -> String {
    if collection.waiting == 0 {
        return String::new();
    }
    let overflow = if collection.overflowed {
        "; more entries remain on the mount without a retry"
    } else {
        ""
    };
    format!(
        "{} could not be removed{overflow}\n",
        count(collection.waiting, "stored entry", "stored entries")
    )
}

/// The endpoint at [`INDEX_TEMPLATE`](crate::INDEX_TEMPLATE).
pub(crate) struct IndexEndpoint {
    pub(crate) inner: Arc<Inner>,
}

impl IndexEndpoint {
    async fn describe_index(&self, inv: &Invocation<'_>, n: &str) -> Result<Representation> {
        let face = face(inv, &[TEXT, TURTLE], "an index")?;
        require(inv, &read_index_scope(n), &format!("reading index `{n}`"))?;
        inv.depends_on(change_thread(n));
        let restored = self.inner.restored(inv, n).await?;
        let indexes = self.inner.indexes.lock().expect("index lock");
        let Some(state) = restored
            .as_ref()
            .map(|s| s.state())
            .or_else(|| indexes.get(n))
        else {
            return Err(Error::NotFound(format!(
                "index `{n}` is not built: add a member with `sink \
                 urn:vector:member:index:{n}:passage:{{p}}`, or build it empty with `sink \
                 {INDEX_PREFIX}{n}`"
            )));
        };
        let d = &state.declaration;
        let passages = state.backend.passages();
        let exact = state.backend.exact();
        let list = member_list_digest(&passages);
        let bytes = if face == TEXT {
            let digest = match &state.digest {
                Some(digest) => format!("model digest {digest}"),
                None => "no model digest yet: the index holds no vectors".to_string(),
            };
            format!(
                "index {n}\nbackend {}\n{}\nmodel {}\n{digest}\n{}\n{}\nmember list {list}\nk at \
                 most {}\n{}\n",
                d.backend,
                if exact { "exact" } else { "approximate" },
                d.model,
                count(d.dimensions, "dimension", "dimensions"),
                count(passages.len(), "member", "members"),
                d.max_k,
                if restored.is_some() {
                    "the index is persisted"
                } else {
                    "the index is not persisted"
                }
            )
            .into_bytes()
        } else {
            let subject = named(&format!("{INDEX_PREFIX}{n}"))?;
            let mut triples = vec![
                Triple::new(subject.clone(), named(RDF_TYPE)?, term("Index")),
                Triple::new(
                    subject.clone(),
                    term("declaration"),
                    named(&format!("{DECLARATION_PREFIX}{n}"))?,
                ),
                Triple::new(
                    subject.clone(),
                    term("backend"),
                    Literal::new_simple_literal(&d.backend),
                ),
                Triple::new(subject.clone(), term("exact"), Literal::from(exact)),
                Triple::new(
                    subject.clone(),
                    term("persisted"),
                    Literal::from(restored.is_some()),
                ),
                Triple::new(
                    subject.clone(),
                    term("model"),
                    Literal::new_simple_literal(&d.model),
                ),
                Triple::new(
                    subject.clone(),
                    term("dimensions"),
                    Literal::from(d.dimensions as i64),
                ),
                Triple::new(
                    subject.clone(),
                    term("memberCount"),
                    Literal::from(passages.len() as i64),
                ),
                Triple::new(
                    subject.clone(),
                    term("memberListDigest"),
                    Literal::new_simple_literal(&list),
                ),
                Triple::new(
                    subject.clone(),
                    term("maxK"),
                    Literal::from(i64::from(d.max_k)),
                ),
            ];
            if let Some(digest) = &state.digest {
                triples.push(Triple::new(
                    subject,
                    term("modelDigest"),
                    Literal::new_simple_literal(digest),
                ));
            }
            turtle(&triples, &format!("index `{n}`"))?
        };
        Ok(Representation::new(ReprType::new(face), bytes).cacheable())
    }

    async fn rebuild(&self, inv: &Invocation<'_>, n: &str) -> Result<Representation> {
        require(
            inv,
            &write_index_scope(n),
            &format!("rebuilding index `{n}`"),
        )?;
        if inv
            .inline_arg("content")
            .is_ok_and(|body| !body.iter().all(u8::is_ascii_whitespace))
        {
            return Err(Error::InvalidArgument {
                name: "content".to_string(),
                detail: format!(
                    "a rebuild of index `{n}` takes no body: it is built from its declaration, \
                     its member list and their embeddings"
                ),
            });
        }
        let declaration = declaration::read(inv, n).await?;
        let factory = self.inner.factory(&declaration.backend)?.clone();
        let stored = self.inner.stored(inv, n).await?;
        let persistent = stored.mounted() && declaration.backend == FLAT;
        let from_file =
            matches!(&stored, Stored::File(_, state) if !matches!(state, State::Retired));
        let discarded_members = from_file && !matches!(&stored, Stored::File(_, State::Ready(_)));
        let members: Vec<String> = match &stored {
            Stored::File(_, State::Ready(prior)) => prior.members.keys().cloned().collect(),
            // Rebuilding replaces unreadable bytes rather than trusting a partial member list.
            _ if discarded_members => Vec::new(),
            _ => self
                .inner
                .indexes
                .lock()
                .expect("index lock")
                .get(n)
                .map(|s| s.backend.passages())
                .unwrap_or_default(),
        };
        announce(inv, n).await?;
        let mut digest: Option<String> = None;
        let mut snapshot = persistent.then(|| Snapshot::empty(&declaration));
        let mut backend = (!persistent).then(|| factory(declaration.dimensions));
        if persistent || from_file {
            persistence::check_state_sink(inv, n).await?;
        }
        let mut prepared = Vec::new();
        let checked_digest = if let Some(snapshot) = &snapshot {
            snapshot.check_rebuild_room(&members)?;
            let active = snapshot.current_digest(inv).await?;
            let mut checked = BTreeSet::new();
            for passage in &members {
                let text = read_passage(inv, &declaration, passage).await?;
                let hash = sha256_hex(text.as_bytes());
                checked.insert(hash.clone());
                prepared.push(hash);
            }
            snapshot.check_rebuild_minimum_size(checked.len())?;
            for hash in &prepared {
                if checked.remove(hash) {
                    persistence::check_entry_sink(inv, n, &active, hash).await?;
                }
            }
            Some(active)
        } else {
            None
        };
        for (index, passage) in members.iter().enumerate() {
            // Avoid holding the corpus text in memory. If it changed between reads, do
            // not embed text whose derived storage target we did not check.
            let text = read_passage(inv, &declaration, passage).await?;
            let hash = sha256_hex(text.as_bytes());
            if prepared.get(index).is_some_and(|held| held != &hash) {
                return Err(Error::Conflict(format!(
                    "passage {passage} changed while rebuilding index `{n}`; sink it again"
                )));
            }
            let (got, vector) = embed_passage(inv, &declaration, passage, &text).await?;
            match &digest {
                Some(held) if *held != got => {
                    return Err(Error::Conflict(format!(
                        "rebuilding index `{n}` met two digests of model {}, {held} and {got}: the \
                         model changed during the rebuild; sink it again",
                        declaration.model
                    )))
                }
                _ => digest = Some(got),
            }
            if let Some(snapshot) = &mut snapshot {
                let held = digest.as_deref().expect("the embedder answered a digest");
                snapshot.insert_rebuilt(passage, held, hash, vector)?;
            } else if let Some(backend) = &mut backend {
                backend.insert(passage, &vector);
            }
        }
        let (count_line, failed) = if let Some(mut snapshot) = snapshot {
            snapshot.digest.clone_from(&digest);
            snapshot.check_digest(inv).await?;
            if let (Some(checked), Some(actual)) = (&checked_digest, &digest) {
                require_checked_digest(n, checked, actual)?;
            }
            let failed = persistence::save(
                inv,
                n,
                &stored,
                Some(&mut snapshot),
                self.inner.snapshots.as_ref(),
                true,
            )
            .await?;
            self.inner.indexes.lock().expect("index lock").remove(n);
            (count(snapshot.members.len(), "member", "members"), failed)
        } else {
            let backend = backend.expect("volatile rebuild has a backend");
            let failed = if from_file {
                // A rebuild to a different backend retires the previous flat snapshot.
                persistence::save(inv, n, &stored, None, self.inner.snapshots.as_ref(), false)
                    .await?
            } else {
                persistence::CollectionOutcome::default()
            };
            let mut indexes = self.inner.indexes.lock().expect("index lock");
            let now: Vec<String> = indexes
                .get(n)
                .map(|s| s.backend.passages())
                .unwrap_or_default();
            if !from_file && now != members {
                return Err(Error::Conflict(format!(
                    "the members of index `{n}` changed during the rebuild; sink it again"
                )));
            }
            let line = count(backend.len(), "member", "members");
            indexes.insert(
                n.to_string(),
                IndexState {
                    declaration: declaration.clone(),
                    digest: digest.clone(),
                    backend,
                },
            );
            (line, failed)
        };
        announce(inv, n).await?;
        let digest = match digest {
            Some(d) => format!("digest {d}"),
            None => "no vectors".to_string(),
        };
        let recovery = if discarded_members {
            "; the unreadable member list was discarded, so add its passages again"
        } else {
            ""
        };
        let collection = collection_notice(failed);
        Ok(plain(format!(
            "rebuilt index {n}: {count_line}, model {} {digest}{recovery}\n{collection}",
            declaration.model
        )))
    }
}

#[async_trait]
impl Endpoint for IndexEndpoint {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation> {
        let n = index_binding(inv)?;
        match inv.request.verb {
            Verb::Source => self.describe_index(inv, n).await,
            Verb::Sink => self.rebuild(inv, n).await,
            other => Err(Error::InvalidArgument {
                name: "verb".to_string(),
                detail: format!("an index answers source and sink, not {other:?}"),
            }),
        }
    }

    fn describe(&self) -> Description {
        Description::new(INDEX_ID)
            .title("Vector index")
            .summary(
                "Index {n}, a cache of its members' vectors. A flat index can persist through \
                 host-bound storage. source describes it, never its vectors: the backend, whether \
                 answers are exact, whether the index is persisted, the \
                 model and the digest its vectors were made with, the dimensions, the member \
                 count, the digest of the member list and the bound on k (text/plain by default, \
                 as=text/turtle). sink with no body rebuilds it from its declaration, its member \
                 list and their embeddings, reading each passage under the caller's capability.",
            )
            .verb(Verb::Meta)
            .action(
                ActionSpec::new(Verb::Source)
                    .summary("describe the index")
                    .requires(READ_INDEX)
                    .input(index_n_binding())
                    .output(TEXT)
                    .output(TURTLE),
            )
            .action(
                ActionSpec::new(Verb::Sink)
                    .summary("rebuild the index from its declaration, members and embeddings")
                    .requires(WRITE_INDEX)
                    .requires(FS_READ)
                    .input(index_n_binding())
                    .output(TEXT),
            )
    }
}

/// The endpoint at [`MEMBER_TEMPLATE`](crate::MEMBER_TEMPLATE).
pub(crate) struct MemberEndpoint {
    pub(crate) inner: Arc<Inner>,
}

fn passage_binding<'a>(inv: &'a Invocation<'_>) -> Result<&'a str> {
    let p = inv
        .bindings
        .get("p")
        .ok_or_else(|| Error::MissingArgument("p".to_string()))?;
    if p.len() > 2048 || ikigai_core::Iri::parse(p).is_err() {
        return Err(Error::InvalidArgument {
            name: "p".to_string(),
            detail: format!("`{p}` is not a passage name: a passage is named by an IRI"),
        });
    }
    Ok(p)
}

impl MemberEndpoint {
    async fn add(&self, inv: &Invocation<'_>, n: &str, p: &str) -> Result<Representation> {
        require(
            inv,
            &write_index_scope(n),
            &format!("adding a member to index `{n}`"),
        )?;
        let declaration = declaration::read(inv, n).await?;
        self.inner.factory(&declaration.backend)?;
        {
            let indexes = self.inner.indexes.lock().expect("index lock");
            if let Some(state) = indexes.get(n) {
                if !state.declaration.same_vectors(&declaration) {
                    return Err(declaration_changed(n, &state.declaration, &declaration));
                }
            }
        }
        let stored = self.inner.stored(inv, n).await?;
        if stored.mounted() && declaration.backend == FLAT {
            return self.add_persisted(inv, &declaration, p, &stored).await;
        }
        if let Some(snapshot) = stored.snapshot(n)? {
            return Err(declaration_changed(
                n,
                &snapshot.declaration(),
                &declaration,
            ));
        }
        let text = read_passage(inv, &declaration, p).await?;
        let (digest, vector) = embed_passage(inv, &declaration, p, &text).await?;
        announce(inv, n).await?;
        let line = {
            let mut indexes = self.inner.indexes.lock().expect("index lock");
            let state = match indexes.get_mut(n) {
                Some(state) => state,
                None => {
                    let backend = self.inner.factory(&declaration.backend)?(declaration.dimensions);
                    indexes.entry(n.to_string()).or_insert(IndexState {
                        declaration: declaration.clone(),
                        digest: None,
                        backend,
                    })
                }
            };
            if !state.declaration.same_vectors(&declaration) {
                return Err(declaration_changed(n, &state.declaration, &declaration));
            }
            match &state.digest {
                Some(held) if *held != digest => {
                    return Err(digest_mismatch(n, &declaration.model, held, &digest))
                }
                Some(_) => {}
                None => state.digest = Some(digest),
            }
            // The k bound is not part of the vectors: a changed one takes effect here.
            state.declaration = declaration;
            let verb = if state.backend.contains(p) {
                "refreshed"
            } else {
                "added"
            };
            state.backend.insert(p, &vector);
            let preposition = if verb == "added" { "to" } else { "in" };
            format!(
                "{verb} {p} {preposition} index {n}: {}\n",
                count(state.backend.len(), "member", "members")
            )
        };
        announce(inv, n).await?;
        Ok(plain(line))
    }

    async fn add_persisted(
        &self,
        inv: &Invocation<'_>,
        declaration: &Declaration,
        p: &str,
        stored: &Stored,
    ) -> Result<Representation> {
        let n = &declaration.index;
        let mut snapshot = match stored.snapshot(n)? {
            Some(prior) => {
                let held = prior.declaration();
                if !held.same_vectors(declaration) {
                    return Err(declaration_changed(n, &held, declaration));
                }
                prior.check_digest(inv).await?;
                (**prior).clone()
            }
            None => Snapshot::empty(declaration),
        };
        let active = snapshot.current_digest(inv).await?;
        persistence::hydrate(inv, &mut snapshot).await?;
        let text = read_passage(inv, declaration, p).await?;
        let hash = sha256_hex(text.as_bytes());
        snapshot.check_room(Some((p, &hash)))?;
        persistence::check_state_sink(inv, n).await?;
        persistence::check_entry_sink(inv, n, &active, &hash).await?;
        let (digest, vector) = embed_passage(inv, declaration, p, &text).await?;
        if let Some(held) = &snapshot.digest {
            if held != &digest {
                return Err(digest_mismatch(n, &declaration.model, held, &digest));
            }
        }
        snapshot.check_against(inv, &digest).await?;
        require_checked_digest(n, &active, &digest)?;
        snapshot.digest = Some(digest);
        let (verb, preposition) = if snapshot.members.contains_key(p) {
            ("refreshed", "in")
        } else {
            ("added", "to")
        };
        snapshot.insert(p, hash, vector)?;
        snapshot.set_max_k(declaration.max_k);
        announce(inv, n).await?;
        let failed = persistence::save(
            inv,
            n,
            stored,
            Some(&mut snapshot),
            self.inner.snapshots.as_ref(),
            false,
        )
        .await?;
        announce(inv, n).await?;
        let collection = collection_notice(failed);
        Ok(plain(format!(
            "{verb} {p} {preposition} index {n}: {}\n{collection}",
            count(snapshot.members.len(), "member", "members")
        )))
    }

    async fn remove(&self, inv: &Invocation<'_>, n: &str, p: &str) -> Result<Representation> {
        require(
            inv,
            &write_index_scope(n),
            &format!("removing a member from index `{n}`"),
        )?;
        let stored = self.inner.stored(inv, n).await?;
        if let Some(prior) = stored.snapshot(n)? {
            let mut snapshot = (**prior).clone();
            // Membership deletion is safe even when the model has changed. It never
            // instantiates the backend or compares vectors.
            let removed = snapshot.remove(p);
            let members = count(snapshot.members.len(), "member", "members");
            if !removed {
                return Ok(plain(format!(
                    "{p} is not a member of index {n}: {members}\n"
                )));
            }
            announce(inv, n).await?;
            let failed = persistence::save(
                inv,
                n,
                &stored,
                Some(&mut snapshot),
                self.inner.snapshots.as_ref(),
                false,
            )
            .await?;
            announce(inv, n).await?;
            let collection = collection_notice(failed);
            return Ok(plain(format!(
                "removed {p} from index {n}: {members}\n{collection}"
            )));
        }
        let held = {
            let indexes = self.inner.indexes.lock().expect("index lock");
            indexes
                .get(n)
                .map(|s| (s.backend.contains(p), s.backend.len()))
        };
        // A delete is idempotent: removing what is not there changes nothing and says so.
        if !matches!(held, Some((true, _))) {
            let len = held.map_or(0, |(_, len)| len);
            return Ok(plain(format!(
                "{p} is not a member of index {n}: {}\n",
                count(len, "member", "members")
            )));
        }
        announce(inv, n).await?;
        let line = {
            let mut indexes = self.inner.indexes.lock().expect("index lock");
            let len = match indexes.get_mut(n) {
                Some(state) => {
                    state.backend.remove(p);
                    state.backend.len()
                }
                None => 0,
            };
            format!(
                "removed {p} from index {n}: {}\n",
                count(len, "member", "members")
            )
        };
        announce(inv, n).await?;
        Ok(plain(line))
    }

    async fn exists(&self, inv: &Invocation<'_>, n: &str, p: &str) -> Result<Representation> {
        require(inv, &read_index_scope(n), &format!("reading index `{n}`"))?;
        inv.depends_on(change_thread(n));
        let restored = self.inner.restored(inv, n).await?;
        let held = {
            let indexes = self.inner.indexes.lock().expect("index lock");
            restored.as_ref().map_or_else(
                || indexes.get(n).is_some_and(|s| s.backend.contains(p)),
                |snapshot| snapshot.members.contains_key(p),
            )
        };
        Ok(plain(if held { "true" } else { "false" }.to_string()).cacheable())
    }
}

#[async_trait]
impl Endpoint for MemberEndpoint {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation> {
        let n = index_binding(inv)?;
        let p = passage_binding(inv)?;
        match inv.request.verb {
            Verb::Sink => self.add(inv, n, p).await,
            Verb::Delete => self.remove(inv, n, p).await,
            Verb::Exists => self.exists(inv, n, p).await,
            other => Err(Error::InvalidArgument {
                name: "verb".to_string(),
                detail: format!("a member answers sink, delete and exists, not {other:?}"),
            }),
        }
    }

    fn describe(&self) -> Description {
        let bindings = || {
            [
                index_n_binding(),
                ArgSpec::new("p")
                    .summary("the passage's name, an IRI the caller may read")
                    .class(XSD_ANY_URI)
                    .binding(),
            ]
        };
        let action = |verb: Verb, summary: &str, requires: &[&str]| {
            let mut spec = ActionSpec::new(verb).summary(summary).output(TEXT);
            for r in requires {
                spec = spec.requires(*r);
            }
            for b in bindings() {
                spec = spec.input(b);
            }
            spec
        };
        Description::new(MEMBER_ID)
            .title("Vector index member")
            .summary(
                "Passage {p} in index {n}. sink reads the passage's text through the kernel under \
                 the caller's capability, embeds it with the index's model and inserts it; a \
                 digest other than the index's is refused, naming both. delete removes it at \
                 once, and no nearest answers it after. exists says whether it is in the index. \
                 Each change cuts the index's thread. The text is never kept: the index holds the \
                 name and the vector.",
            )
            .verb(Verb::Meta)
            .action(action(
                Verb::Sink,
                "add the passage to the index",
                &[WRITE_INDEX, FS_READ],
            ))
            .action(action(
                Verb::Delete,
                "remove the passage from the index",
                &[WRITE_INDEX],
            ))
            .action(action(
                Verb::Exists,
                "whether the passage is in the index",
                &[READ_INDEX],
            ))
    }
}

/// The endpoint at [`CHANGE_TEMPLATE`](crate::CHANGE_TEMPLATE): a `sink` that changes nothing
/// and is written to so the kernel cuts the thread named after it.
///
/// It takes the grant that writes the index. ⚠ The kernel still cuts the target of a write that
/// ran and was refused, so a caller holding a write grant for some OTHER index costs this
/// index's readers one recomputation (as ikigai-store's graph-written door says of itself).
pub(crate) struct ChangeEndpoint;

#[async_trait]
impl Endpoint for ChangeEndpoint {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation> {
        let n = index_binding(inv)?;
        match inv.request.verb {
            Verb::Sink => {
                require(
                    inv,
                    &write_index_scope(n),
                    &format!("invalidating cached reads of index `{n}`"),
                )?;
                Ok(plain(format!("invalidated cached reads of index {n}\n")))
            }
            other => Err(Error::InvalidArgument {
                name: "verb".to_string(),
                detail: format!("a change thread answers sink, not {other:?}"),
            }),
        }
    }

    fn describe(&self) -> Description {
        Description::new(CHANGE_ID)
            .title("Vector index change thread")
            .summary(
                "Written by every member change and rebuild of index {n}, so the kernel cuts the \
                 thread named after it, which nearest, the index description and a member's \
                 exists hang from. A sink here changes no data; it takes \
                 urn:cap:vector:write:index:name:{n}.",
            )
            .verb(Verb::Meta)
            .action(
                ActionSpec::new(Verb::Sink)
                    .summary("cut the index's thread")
                    .requires(WRITE_INDEX)
                    .input(index_n_binding())
                    .output(TEXT),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ikigai_core::{Bindings, Capability, Request};

    #[test]
    fn member_add_enforces_the_exact_grant_without_kernel_admission() {
        let endpoint = MemberEndpoint {
            inner: crate::Vectors::new().with_persistence().inner,
        };
        let request = Request::new(
            Verb::Sink,
            iri("urn:vector:member:index:a:passage:urn:example:p").unwrap(),
        );
        let mut bindings = Bindings::new();
        bindings.insert("n", "a");
        bindings.insert("p", "urn:example:p");
        let capability = Capability::scoped([write_index_scope("b"), FS_READ.to_string()]);
        let inv = Invocation::detached(&request, &bindings, &capability);
        assert!(
            matches!(futures::executor::block_on(endpoint.invoke(&inv)), Err(Error::Denied(why))
            if why.to_string().contains(&write_index_scope("a")))
        );
    }
}
