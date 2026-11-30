### Fixed

- A `CALL { … }` body or `WHEN`/`ELSE` arm without `RETURN` that ends in a procedure
  call now passes each outer row through once, as Neo4j does: a concluding
  `CALL proc() YIELD …` no longer multiplies the outer row by the call's rows, a
  concluding void call (`CALL db.awaitIndexes()`) no longer drops it, and a top-level
  `WHEN` arm ending in a call returns no rows. A `NEXT` stage ending in a void call now
  feeds the next stage one row, like a write stage. A standalone
  `CALL proc() YIELD …` statement is unchanged.
