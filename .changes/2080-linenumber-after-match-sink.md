### Fixed

- After a `LOAD CSV`, `linenumber()` and `file()` no longer answer null
  following a `MATCH … WITH … ORDER BY … LIMIT` window, and an `ORDER BY`
  key in such a `WITH` may read them; they return the row's number and
  source, as Neo4j does (ADR-0731).
