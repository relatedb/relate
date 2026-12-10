### Fixed

- A `CREATE INDEX` or `CREATE CONSTRAINT` that a same-name or equivalent
  index or constraint blocks now fails with the Neo4j reference error class
  (`22N65`, `22N66`, `22N67`, `22N70`, `22N71`) instead of a generic
  semantic error, and a `SEARCH` naming an index of another kind (for
  example a uniqueness constraint's backing index) raises the typed
  `WrongIndexType` error in Rust (ADR-0878).
