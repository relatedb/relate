### Fixed

- A read-only open of a checkpointed store whose WAL directory holds no
  segment (for example a store copied without its empty trailing segment)
  now succeeds and creates no files, instead of failing with "read-only
  open requires an existing WAL".
