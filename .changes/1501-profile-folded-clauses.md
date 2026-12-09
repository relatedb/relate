### Fixed

- `PROFILE` now records operator metrics (`Rows`, `Time (ms)`, `Total (ms)`,
  `Db Hits`, `Memory (Bytes)`) on `EagerAggregation` and sibling `MATCH`
  operators folded or fused into a preceding `MATCH` clause instead of leaving
  them unmeasured (`-`), and `--mode speedscope` exports those plans without
  failing with `an operator carries no PROFILE metrics` or collapsing folded
  operators to zero width.
