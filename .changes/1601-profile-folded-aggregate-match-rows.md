### Fixed

- `PROFILE` of an aggregate a fold answers reports the rows the `MATCH`
  matched as the seek's or expansion's `Rows`, as 1.5.0 did, instead of the
  one folded row (or the group count), and no longer raises a spurious
  `EstimationMiss` for a right estimate. `MATCH (t:Town) WHERE t.pop < 28
  RETURN count(t)` shows the index seek at 27 rows, not 1; the same holds for
  the relationship count, the grouped and `sum` path folds and the distinct
  count. Reported by Harsh Bhanushali (#1580).
