### Changed

- Semantic errors about patterns, clauses and their items now carry the same
  `(line, column (offset))` position as expression errors, on every surface
  that exposes one: a redeclared variable, a `CREATE` relationship with no
  type, direction or a variable length, a misplaced `RETURN`, a
  `UNION` column mismatch, a bad `SET` source, an unfulfillable index hint and
  the `SHOW` composition rules among them. A position is the one Neo4j
  prints for the same statement. Position-anchoring of expression errors
  moved to the operator token for infix, postfix and property expressions
  (`1 + 2 AND true` now points at the `+`), as Neo4j does.
