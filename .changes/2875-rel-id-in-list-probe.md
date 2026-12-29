### Changed

- A small `id(r)` / `elementId(r)` `IN` list paged in `id(r)` order now probes the
  listed relationships directly instead of walking the whole relationship store, so
  `WHERE id(r) IN [..] ORDER BY id(r) LIMIT k` reads the listed relationships
  instead of every one.
