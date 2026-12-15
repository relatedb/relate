### Fixed

- Aggregating and `DISTINCT` `WITH`/`RETURN` projections now resolve restated
  implicit-grouping expressions (including correlated pattern comprehensions)
  in `WHERE` and `ORDER BY` against the projected column instead of
  re-evaluating them against dropped pre-projection variables.
