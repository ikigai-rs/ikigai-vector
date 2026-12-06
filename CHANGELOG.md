# Changelog

## 0.1.2

- Flat indexes can restore members and embeddings through kernel mounts. Atomic snapshots
  use format version 1. No earlier release wrote persisted state, so there is no older
  format to migrate.
- Text index descriptions say whether the index is persisted.

## 0.1.1

- Moved to ikigai-core 0.5.7.
