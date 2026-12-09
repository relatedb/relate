### Fixed

- Statements that chain updating clauses over more than 1,024 rows now give
  the serial clause-order result. Before, `UNWIND range(1, 5000) AS x MERGE
  (m:Zed {name: 'Heat'}) SET m.name = 'a'` created five nodes, two writes of
  one key landed out of order, a read of a key another clause writes saw
  only part of the writes, and a returned entity carried an early batch's
  state. Clauses that touch disjoint labels and keys keep streaming batch by
  batch.
