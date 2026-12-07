# ikigai-vector

Vector search as [ikigai](https://github.com/ikigai-rs) resources: one contract, pluggable
backends. Given a question's text, it answers the **names** of the nearest passages, never their
text, so reading what a name holds stays under the caller's own capability.

The design is [docs/design.md](docs/design.md); this README is the contract that follows it.

## Resource map

| Set | Name | Kind | Verb | Status |
|---|---|---|---|---|
| index declaration | `urn:vector:declaration:index:{n}` | ATOM (config) | `source` | built |
| index | `urn:vector:index:name:{n}` | ATOM (a materialized cache) | `source`, `sink` (rebuild) | built |
| member | `urn:vector:member:index:{n}:passage:{p}` | Sink edge | `sink`, `delete`, `exists` | built |
| embedding | `urn:vector:embedding:model:{m}:hash:{h}` | composition | `source` | built |
| nearest | `urn:vector:nearest:index:{n}` (`text=`, `k=`) | composition | `source` | built |
| change thread | `urn:vector:change:index:{n}` | Sink edge (no data) | `sink` | built |
| persisted member list | `urn:vector:state:index:{n}` | ATOM (host mount) | `source`, `sink` | built for `flat` |
| persisted embedding | `urn:vector:stored-embedding:index:{n}:digest:{d}:hash:{h}` | ATOM (host mount) | `source`, `sink` | built for `flat` |
| active model digest | `urn:vector:model-digest:index:{n}` (`model=`, optional `provider=`) | ATOM (host mount) | `source` | used by persisted `flat` indexes |

- **The index declaration** is the Turtle file `<config home>/vector/index/{n}.ttl`, read through
  the kernel as `urn:vector:file:path:index/{n}.ttl`, which the host binds over the config home's
  `vector` directory (with `ikigai-fs`, say). `<>` names the declaration itself:

  ```turtle
  @prefix vector: <https://ikigai-rs.dev/ns/vector#> .
  <> a vector:IndexDeclaration ;
     vector:backend "flat" ;          # optional: flat is the default
     vector:model "embeddinggemma" ;  # required: the model as ikigai-llm installs it
     vector:provider "ollama" ;       # optional: without it, urn:llm:embed's default
     vector:dimensions 768 ;          # required: what the model is expected to produce
     vector:maxK 50 .                 # optional: the bound on k, 50 by default
  ```

  A blank node is refused, and so is a malformed value. Faces: `text/plain` (default) and
  `text/turtle`, which states the defaults too.
- **The index** answers a description, never vectors: the backend, exact or approximate, the
  model and the digest its vectors were made with, the dimensions, the member count, the digest of
  the member list (`sha256:` over each name and a newline, in byte order) and the bound on `k`.
  Faces: `text/plain` (default) and `text/turtle`. The text face says whether it is persisted.
  `sink` with no body rebuilds it from its
  declaration, its member list and their embeddings; with no members yet, it builds an empty one.
- **A member** `sink` reads the passage's text through the kernel under the caller's capability,
  embeds it with the index's model and inserts it. `delete` removes it at once (idempotent: a
  passage that is not a member says so and changes nothing). `exists` answers `true` or `false`.
- **The embedding** is `urn:llm:embed model={m}` over a text whose SHA-256 is `{h}`. The text is
  passed as `text=` and checked against the hash; without it the name is `NotFound`, naming the
  member endpoint as the way in, since a hash alone cannot be embedded. `application/json`.
  Cacheable on the text and the model, and it carries `urn:llm:embed`'s threads.
- **Nearest** embeds the query with the index's model and answers passage names with rank and
  score. Faces: `text/plain` (default), `text/turtle`, `application/json`:

  ```text
  2 passages, exact, model embeddinggemma digest sha256:…
    1. urn:knowledge:passage:document:…:range:1200-1980  score 0.812345
    2. urn:knowledge:passage:document:…:range:0-640  score 0.799120
  ```

  `k` runs from 1 to the declaration's bound; out of range is `InvalidArgument` naming `k` and the
  bound. The query text is never quoted back in an error or a trace note.
- **The change thread** exists because the kernel cuts only the thread named after a write's
  target, and an endpoint cannot cut another one. Every member change and rebuild also writes
  `urn:vector:change:index:{n}` (as ikigai-store writes `urn:iki:store:graph-written:{graph}`),
  and nearest, the description and `exists` hang from it. It changes no data.
- **Persisted members and embeddings** use a member list per flat index and one entry per
  distinct embedding. Writes publish the embedding first and the member list last, so an
  interrupted write leaves the previous list readable. A restart restores membership and vectors
  without reading passages or running the embedder. A nearest query whose text hash is already in
  the index also runs without the model; an unseen query still needs its own embedding.
  Queries never write persisted state.
- **The active model digest** lets a persisted index check the model without embedding text.
  If the digest differs, description, `exists`, `nearest` and member `sink` refuse until a
  rebuild. A member `delete` can still remove an edge without loading a vector into the backend.

## Two digests are never compared

The index records the model digest its vectors were made with. A member whose embedding carries
another digest is refused (`Conflict`), and so is a query, each naming both digests; a rebuild
re-embeds every member at the current digest. A declaration that changes the model, the provider,
the backend or the dimensions is refused the same way until the index is rebuilt; a changed bound
on `k` takes effect at the next member change or rebuild.

## Capabilities

Per index, never spanning indexes; each endpoint declares the family and refuses another index by
its own rule with a typed `Denied`:

| Token | Grants |
|---|---|
| `urn:cap:vector:read:index:name:{n}` | `nearest` on `{n}`, the index description, a member's `exists` |
| `urn:cap:vector:write:index:name:{n}` | a member's `sink` and `delete`, the rebuild, the change thread |
| `urn:cap:vector:read:declaration:index:{n}` | the declaration |

The endpoints that read the declaration file (the declaration, a member `sink`, the rebuild) also
declare `urn:cap:fs:read:*`, since that read is the caller's and the conventional mount judges it
by path. **Reading a passage is never granted here.** One index per corridor (a corpus and a
readable set of graphs), never one index filtered afterward (design, section 4).

## Mounting persisted state

Persistence is off by default. Use `Vectors::new().with_persistence()` before calling `space()`,
and bind the three persistence mounts beside the declaration, passage and embedding endpoints.
With the opt-in and a bound state mount, the built-in flat backend persists; without either, the
index remains in memory. Other backends remain in memory. The index description reports this
in plain text and as `vector:persisted` in Turtle.

- `STATE_TEMPLATE` (`urn:vector:state:index:{n}`) holds the member list and model settings
  for index `n`. Its `source` returns `text/plain` and returns `NotFound` only if the file does
  not exist. Its `sink` atomically publishes UTF-8 `content` with `if-match` set to the previous
  representation's content ID, or `if-none-match=*` for creation. A failed condition returns
  `Conflict`; a failed staging write leaves the old file intact.
- `STORED_EMBEDDING_TEMPLATE` (`urn:vector:stored-embedding:index:{n}:digest:{d}:hash:{h}`)
  holds one embedding. `d` is the lowercase hexadecimal encoding of the UTF-8 bytes of the model
  digest, and `h` is the lowercase SHA-256 of passage text. `source` returns `text/plain`;
  `sink` supports the same atomic conditional writes, and `delete` removes the entry. The module
  creates an entry before publishing the member list. After publishing, it tries to delete
  the entries the previous list named and the new one does not (a member `delete`, a changed
  passage, a rebuild). A reader that finds a listed entry missing re-reads the member list once, since a
  writer may have collected it after the reader's read; still missing, it refuses. If the mount
  reports that a file changed while being read, the module retries once and asks the caller to
  retry if the conflict persists. Rebuild can replace an entry conditionally. When an add or
  refresh encounters an existing valid entry for the same digest and text hash, the stored
  vector wins. The model digest is limited to 127 bytes
  so its hexadecimal name fits within a 255-byte file-name component.
- `MODEL_DIGEST_TEMPLATE` (`urn:vector:model-digest:index:{n}`) returns the active digest as
  `text/plain` without embedding, given `model=` and an optional `provider=`. It must return the
  digest that the embedder would return for the same arguments.

A mount that both accepts a Sink without content as an empty write and ignores `if-match` can lose the existing file during the write admission check.

All three mounts run under the caller's capability. State and embedding `sink` require the exact
index write grant; their `source` and digest `source` require either that grant or the exact index
read grant. The host must not expose persisted vectors to a caller lacking the corresponding
index grant. State and embedding files must be read without stale caches across kernels; notify
kernels of external changes or serve reads uncacheably. The module bounds the active index and
makes a best-effort attempt to collect the entries it stops using. The stored-embedding mount
must answer Delete. Over `ikigai-fs`, the writer needs `urn:cap:fs:delete:` on the embedding
directory. An interrupted write or failed collection can
leave an unreferenced entry behind. A committed write reports the total number of entries still waiting for removal in that instance and index, including retries from earlier writes.
Normal reads ignore unreferenced entries. An add of the same text may reuse one if valid, or
replace it if unreadable. A rebuild also replaces an unreadable entry that its new list needs.
Unreferenced entries do not count toward the active index's size limit.

After publishing, collection normally reads and decodes the current list once if there are candidates
to remove. This adds at most one Source with an 8 MiB kernel byte budget, regardless of the
number of deletes. If the run has less than 8 MiB remaining, it instead uses the list it just
published, avoiding a second whole-list read after restart hydration. If the list cannot be read or decoded, nothing in that batch is deleted.
Collection never deletes an entry named by the list it observed. A concurrent writer can
publish a different list any time from that observation through the last Delete in the batch;
when using the published list, that window starts at publication.
Collection can also race a writer that reuses an entry before publishing its list. The mount
does not coordinate those operations atomically. The next successful write to the same index
in the same `Vectors` instance retries unsuccessful removals against its observed list. Those retry
names are held in memory, not on the mount, and a restart forgets them. At most 32 names per
index and instance are retained; excess failed candidates are left on the mount without a retry.

Each file starts with its format version on the first line, a SHA-256 checksum on the second,
and a JSON body. The version 1 member list records names, text hashes, model settings and digest;
each version 1 embedding records its index, digest, text hash and normalized vector. Neither
contains passage or query text. The module bounds the active index to 64 MiB (67,108,864 bytes),
including the encoded member list and each referenced entry once. The same stored bytes count
on write and after restart, where the combined total is checked as entries load. Before embedding an add, the room check reserves
`16 × dimensions + 1,024` bytes for a new entry, which is also its maximum encoded size. The
member list is limited to 8 MiB (8,388,608 bytes) so a file mount can reread it for a conditional
write.

The conservative counts below assume distinct text, passage names of at most 40 bytes,
120 bytes per list row, and 4,096 bytes of list overhead. Smaller vectors or shared text can fit
more members. These counts include the member list and hold after a restart. The 4,995-member restart test
uses crafted maximum-size entries on an in-memory stub mount.

| Dimensions | Members that fit at the largest entry size |
|---|---|
| 384 | 9,207 |
| 768 | 4,995 |
| 1,024 | 3,828 |
| 1,536 | 2,609 |
| 3,072 | 1,334 |

Over real `ikigai-fs` (`tests/fs_mount.rs`), an unchanged list reuses the in-memory snapshot
regardless of the mount's media type, so regular adds do not reread the earlier embeddings.
Each add still grows with the member list it reads and rewrites. In the 5,000-member,
768-dimensional filesystem run on macOS arm64 (debug, rustc 1.100.1), all 5,000 adds took
205.62 s. The add at 100 members took about 11 ms and the add at 2,000 took about 40 ms.
These are individual measurements, not latency bounds. CI runs the filesystem test with 200 such members and a 1,000-member collection
test. Run `cargo test --test fs_mount -- --ignored --nocapture` to time all 5,000 adds, a restart,
a delete and both kinds of rebuild. Set `VECTOR_FS_MEMBERS` for another count.

Before embedding, a persisted add or rebuild checks the passage inputs, the known size limits,
the digest mount, and write admission on the exact state and stored-embedding targets. Add
checks room after reading any stored entries it needs and reading the passage. Rebuild reads
each passage twice, first to check the entry targets by text hash and then to embed without
retaining the whole corpus. It refuses if the text changed between reads.

A write check sends a conditional Sink without content. The mount must check write authority
on the exact path before asking for the body, reject an absent body rather than write an empty
file, and honor conditions on real writes. A missing body, a comparison conflict or a missing
conditional target means the check did not write anything. The check catches missing grants
and other early refusals, but it cannot exercise checks that need the actual body, reserve
capacity, or guarantee that a later publication wins.

An unreadable file refuses reads, never silently becomes an empty index. A recognized file header
with an unsupported version names that version and the supported version. Rebuilding with an intact
member list keeps the members and replaces their vectors, including corrupt embedding files.
Rebuilding from a corrupt, oversized, or unsupported member list that the mount can return
discards that list and starts an empty one, since its members cannot be trusted. Re-add them
from the corpus. If the mount cannot return a file at all, repair the mount before rebuilding.

## Caching: take nearest's names as a value

Nearest hangs on its index's thread, so every member change recomputes it; it is cheap (an
embedding cached on the query text, then a scan). **Never join it into an expensive cached
composite**: a composite takes nearest's names as a VALUE (an argument), so its cache key is the
list of names and it hangs from the passages it reads, not from the index (design, section 3).

## Backends

`flat`, an exact in-process scan with no crate, is the first and default backend: a dot product
over one contiguous `Vec<f32>`, scores rounded to 6 decimal places before ranking, ties by passage
name. It compiles for `wasm32-unknown-unknown`. A host offers another kind with
`Vectors::with_backend`, and every backend meets the same five guarantees, checked through the
kernel by `tests/backend.rs`. An approximate backend waits until a measurement says the scan hurts;
the recall check against `flat` that it would need is not built yet. An external service is mounted
by a host and reached only through the kernel.

## Using it

```rust
use std::sync::Arc;
use ikigai_core::{Fallback, Kernel, Space};

let vectors = ikigai_vector::Vectors::new();
let spaces: Vec<Arc<dyn Space>> = vec![
    Arc::new(vectors.space()),
    // beside it: a file module at urn:vector:file:path:{path}, ikigai-llm's urn:llm:embed,
    // and whatever serves the passages
];
let kernel = Kernel::new(Arc::new(Fallback::new(spaces)));
```

## Vocabulary

`src/vocabulary.ttl` defines every term a declaration or an answer uses, under
`https://ikigai-rs.dev/ns/vector#`. It is not deployed at that namespace yet.

## License

MIT or Apache-2.0, at your option.
