### Fixed

- `PROFILE` of the remaining folded aggregates reports the rows the `MATCH`
  matched as the operator's `Rows`, not the one folded row (or the group
  count), and no longer raises a spurious `EstimationMiss` for a right
  estimate: the variable-length and quantified `count(*)`, the directed
  trail-depth count (`RETURN length(p), count(*)`), and the shortest-path
  count. `MATCH (a:P)-[:F*1..2]->(b:P) RETURN count(*)` now shows the
  expansion at the number of walks it counted instead of 1.
