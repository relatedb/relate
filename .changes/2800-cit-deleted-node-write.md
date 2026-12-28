### Fixed

- A write needing a node an earlier `CALL { … } IN TRANSACTIONS` row
  deleted silently succeeded where Neo4j raises `EntityNotFound`: a
  `CREATE` of a relationship from the node, a label `SET`/`REMOVE` on
  it and a `SET` whose value read it now fail — in the same batch, and
  against a deletion an earlier batch committed (`OF 1 ROWS`, or the
  outer statement after the arm). A constant property write beside a
  delete keeps its no-op, matching both engines (ADR-1067).
