### Fixed

- A `WITH` that only maps rows (a pass-through, constant or computed items,
  `WITH *`, a `WHERE`) after `UNWIND range(…)` or another generator now
  streams its rows to the next clause instead of holding its whole output,
  so `UNWIND range(1, 6000000) AS a WITH a, 1 AS b RETURN count(*)` answers
  instead of failing at the 256 MB single-value limit.
