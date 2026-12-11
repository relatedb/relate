### Fixed

- Python: opening a store another process holds open now raises
  `relate.OperationalError` (kind `StorageError`, message `storage locked:
  <path>`) instead of the generic `relate.DatabaseError` fallback. (REL8-93)
