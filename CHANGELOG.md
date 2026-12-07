# Changelog

## 0.1.2

- `Vectors::with_persistence()` opts in to persistence; it is off by default. With the opt-in,
  flat indexes restore member lists and individually keyed embeddings through the
  `STATE_TEMPLATE`, `STORED_EMBEDDING_TEMPLATE` and `MODEL_DIGEST_TEMPLATE` kernel mounts.
  Files use format version 1. No earlier release wrote persisted state, so there is no older
  format to migrate.
- Plain text and Turtle index descriptions say whether the index is persisted. The Turtle
  face uses the new `vector:persisted` term. Hosts that deploy the vocabulary must update it
  to match version 0.1.2.
- After publishing a member list, the module attempts to delete the stored embeddings it no
  longer names and reports unsuccessful removals. Readers retry a missing listed entry or a
  transient read conflict once.
- `MAX_STATE_BYTES` caps the active state at 64 MiB, including the member list and all referenced
  entries, and `MAX_MEMBER_LIST_BYTES` caps the member list at 8 MiB. Both a live write and a
  restart count the actual encoded bytes.

## 0.1.1

- Moved to ikigai-core 0.5.7.
