### Fixed

- `WITH DISTINCT *`, `RETURN *`, and `OPTIONAL CALL` now preserve all in-scope
  variables across naked and scoped `CALL` subqueries, `LOAD CSV`, procedure
  `YIELD`, `SHOW`, `REPORT STATUS`, `WHEN`/`ELSE`, and `NEXT` stages, including
  on zero-row results and empty `OPTIONAL CALL` bodies (REL8-2508).
