### Fixed

- A pattern comprehension body that quantifies a relationship
  (`[(a)-[:KNOWS]->{1,2}(b) | b]`, `-->+`, `-->*`) is now a syntax error,
  as in Neo4j, instead of running as a variable-length match. The legacy
  `[:KNOWS*1..2]` form stays legal.
