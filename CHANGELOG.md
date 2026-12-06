# Changelog

## 0.1.2

- Flat indexes restore member lists and individually keyed embeddings through the
  `STATE_TEMPLATE`, `STORED_EMBEDDING_TEMPLATE` and `MODEL_DIGEST_TEMPLATE` kernel mounts.
  Files use format version 1. No earlier release wrote persisted state, so there is no older
  format to migrate.
- Text index descriptions say whether the index is persisted.

## 0.1.1

- Moved to ikigai-core 0.5.7.
