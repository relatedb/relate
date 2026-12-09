### Fixed

- Two consecutive `MATCH` clauses whose first is one bare node the second
  reuses (`MATCH (f:Person) MATCH (f)-[:FOLLOWS]->(p:Person)`) now plan as
  the single relationship pattern they mean, so the aggregate path fold
  answers them like the one-pattern and comma spellings. On a 100k-node,
  2.4M-edge graph such a statement failed with "tried to build a single
  value of 256 MB" because a cross-clause hash join built the whole second
  pattern when it walked barely fewer edges than expanding per row; the
  join now needs to walk at most half the edges of the nested expansion,
  and the statement runs.
