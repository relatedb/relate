### Fixed

- A pattern comprehension whose pattern names an outer scalar, list or map
  binding is now the compile-time `VariableTypeConflict` Neo4j raises —
  including in an `ORDER BY` key over a shadowing alias
  (`RETURN 7 AS c1 ORDER BY size([(c1)-[:KNOWS]-(x) | 1])`), which was
  accepted and sorted every row as null — and under a `size(...) > 0`
  emptiness test. A runtime non-node value reaching such a pattern in an
  `ORDER BY` key now fails the statement instead of sorting as null.
