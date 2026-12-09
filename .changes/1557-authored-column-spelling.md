### Fixed

- Unaliased `RETURN` columns for function calls now preserve the spelling
  written in the query (capitalization, GQL aliases, constructor names, and
  outer parentheses), matching Neo4j instead of rewriting them to the
  canonical internal name — for example, `Count([1])`,
  `percentile_cont(3.0, 0.5)`, `stdev_samp(v)`, and
  `Vector([1, 2], 2, INTEGER8)` now appear as those column names instead of
  `count([1])`, `percentileCont(3.0, 0.5)`, `stDev(v)`, and
  `vector([1, 2], 2, INTEGER8)` (REL8-3181).
