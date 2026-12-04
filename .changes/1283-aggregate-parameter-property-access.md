### Fixed

- An aggregate combined with a property access on a client parameter —
  `count(*) * $p.x`, `count(*) * date($d).year`, chained parameter
  properties, and aggregating `ORDER BY`/`WHERE` subclauses — is now
  accepted and evaluated instead of failing with
  `non-aggregated expression must be a grouping key`; properties whose
  target reads a row variable stay rejected.
