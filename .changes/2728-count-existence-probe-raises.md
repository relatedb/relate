### Fixed

- `count(DISTINCT expr) > 0` (and `>= 1`) no longer hides an error a later
  row raises: when the counted expression or the clause `WHERE` can raise,
  the query now reports that error in every insertion order instead of
  answering `true` for some orders — for example `count(DISTINCT 1/n.k) > 0`
  over a row with `k = 0`. This changes such a query's answer from `true` to
  the engine's raised error, matching the reference dialect.
