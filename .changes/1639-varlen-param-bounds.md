### Added

- Preview `varlen-param-bounds` (`RELATE_PREVIEW`, `--preview`): a parameter may
  be a variable-length relationship bound — `MATCH (a)-[:R*1..$n]->(b)`, `*$n`,
  `*$lo..$hi`. Each bound resolves once per statement from the bound parameters
  and plans like the literal spelling. NULL, negative, non-integer and
  out-of-range values are typed errors, a bound above the traversal-depth limit
  fails like the equal literal, and such a statement is not plan-cached. Neo4j
  rejects every parameter-bound form, so this is an extension; off, the
  parameter keeps its floor refusal.
