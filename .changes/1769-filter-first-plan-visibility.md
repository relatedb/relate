### Added

- Filter-first vector search is visible in plans (ADR-0894): `EXPLAIN`
  marks an eligible filtered `SEARCH` with `filter-first: eligible` in the
  `MATCH` operator's details, and `PROFILE`'s vector-scan group carries
  `VectorScanFilterFirst` (plan wire) / `actual.vector_scan.filter_first`
  (`relate.plan/v1`) — `1` when the pre-filter served the run, `0` beside
  a nonzero `VectorScanValue` when it declined to score-first.
