### Fixed

- `SHOW INDEXES` and `SHOW CONSTRAINTS` on a session already on the `system`
  namespace are now rejected like `USE system SHOW INDEXES`, instead of
  running, as a live Neo4j rejects them ("not allowed on a system database").
