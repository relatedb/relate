### Fixed

- `linenumber()` and `file()` no longer answer null after a `MATCH` whose
  `WITH` carries an `ORDER BY … LIMIT` window following a `LOAD CSV`; they
  return the row's number and source, as Neo4j does (ADR-0731).
