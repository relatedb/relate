### Added

- `COMBINE` shows what each source did (ADR-0897): `EXPLAIN` marks every
  vector source the filter-first gate accepts `(filter-first: eligible)`
  inside the `COMBINE (…)` details, and `PROFILE` carries one record per
  source — `CombineSources` (plan wire) / `actual.combine.sources`
  (`relate.plan/v1`) with its path, kind, index, candidates fetched and the
  scan facts of its kind — beside the fused set's size and workspace charge.
  A fulltext scan reports its postings read, documents scored and corpus
  warm or built (`FulltextScan*` / `actual.fulltext_scan`).

### Changed

- `relate::ClauseMetrics` and the wire plan metric types are no longer
  `Copy` (they now carry the `COMBINE` records); clone or borrow them.
