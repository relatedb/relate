### Fixed

- An `ORDER BY` pattern comprehension over a computed alias shadowing a
  node variable (`MATCH (c1:Person) RETURN 0 + 0 AS c1 ORDER BY
  size([(c1)-[*1..2]-(y) | 1])`) is now the plan-time
  `VariableTypeConflict` the literal spelling already raised — the
  constant expression folds to the scalar it denotes. A non-node value
  reaching a pattern's node or fixed-relationship position through any
  engine route — a variable-length `MATCH`, an `OPTIONAL MATCH`,
  `EXISTS { … }`, a pattern comprehension over a runtime-typed alias, or
  an aggregating spelling — now raises `InvalidArgumentType`
  (`Expected to be NODE` / `RELATIONSHIP`) instead of silently matching
  nothing, answering `false`, or counting zero. A null pre-binding still
  matches nothing, and a variable-length rel variable may still be
  pre-bound a relationship list.
