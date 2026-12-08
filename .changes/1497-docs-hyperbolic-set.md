### Fixed

- The reference function docs no longer list `asinh`, `acosh` and `atanh`
  as implemented — the spellings answer as unknown functions (they are
  APOC's `apoc.math.*`, not Cypher; Neo4j ships none of them) — and now
  name the engine's real hyperbolic set, `sinh`, `cosh`, `tanh`, `coth`,
  which `coth` was missing from (REL8-1227)
