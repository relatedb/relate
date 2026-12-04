### Fixed

- A distinct `UNION` inside a `COUNT { … }` subquery whose branches all
  omit `RETURN` is now judged branch-by-branch by the conclusion rule
  the reference engine applies: a branch ending in a procedure call
  without `YIELD` is a legal conclusion (contributing its one unit row),
  while a branch ending in `MATCH`, `WITH`, `UNWIND` or `USE` is
  rejected with the reference's message naming the clause (`Query
  cannot conclude with MATCH (must be a RETURN clause, a FINISH clause,
  an update clause, a unit subquery call, or a procedure call with no
  YIELD)`). Previously every such `UNION` was rejected wholesale with
  `a distinct UNION requires an explicit RETURN in every branch`, which
  also refused the void-call branches the reference accepts:
  `RETURN COUNT { CALL db.awaitIndexes() UNION CALL db.awaitIndexes() } AS c`
  now answers `2`. `UNION ALL` bodies and `EXISTS { … }` bodies are
  unchanged.
