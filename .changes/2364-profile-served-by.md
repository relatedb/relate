### Added

- `PROFILE` now names the index that served an operator: its `Details` text
  carries `served by :Person(name)` (RANGE or TEXT index) or `served by
  <index name>` (POINT, FULLTEXT, VECTOR), the same for every spelling of the
  predicate, and an operator no index served carries none, so an unused index
  is visible without reading timings (ADR-0957).

### Changed

- The public `ClauseMetrics` struct gained a field, `served_by: Vec<String>`
  (the indexes that served the operator). Code that builds `ClauseMetrics` with
  a struct literal outside the crate must add it or use `..Default::default()`
  (ADR-0957). The `relate-executor` clause sink record, `ClauseMetricsRecord`,
  gained the same field, so an out-of-crate literal of it must add it too.
