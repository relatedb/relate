### Fixed

- `CALL { … } IN TRANSACTIONS` runs a body whose later clauses read
  properties its earlier clauses write once per row instead of
  clause-by-clause across the batch, matching Neo4j and the plain
  `CALL` spelling of the same body: the reported two-`SET` shape now
  ends `w = "136"` instead of `w = "666"`, at every batch size.
  Write-only bulk shapes (the bulk `CREATE`, the lone `MERGE` upsert,
  the scope-clause bulk delete) keep the one-crossing batch pass
  (ADR-1066).
