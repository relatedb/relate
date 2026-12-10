### Fixed

- `USE (system) SHOW INDEXES` (and `SHOW CONSTRAINTS`), and the string-literal
  `USE 'system'` spelling, are now rejected like `USE system` instead of
  running against the user database's catalog, as a live Neo4j rejects them
  ("not allowed on a system database").
