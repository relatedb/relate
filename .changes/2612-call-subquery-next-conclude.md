### Fixed

- Reject result-returning unbatched `CALL { … }` subqueries concluding a stage
  before `NEXT` without a final `RETURN` (matching Neo4j's `IncompleteQuery`
  rule).
