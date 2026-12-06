### Fixed

- Arithmetic over a `LOAD CSV` field is a compile-time type error, as in
  Neo4j: `LOAD CSV WITH HEADERS FROM $url AS row RETURN 1 / row.field` and
  `LOAD CSV FROM $url AS row RETURN 1 / row[0]` fail with `Type mismatch:
  expected Float or Integer but was String` before any row is read, instead
  of a run-time type error on the first row. `toInteger(row.field) / 2` and
  `row.field + 1` (string concatenation) are unchanged.
