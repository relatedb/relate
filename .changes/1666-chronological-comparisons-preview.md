### Added

- Reopened the `chronological-comparisons` preview flag
  (`RELATE_PREVIEW=chronological-comparisons`,
  `--preview chronological-comparisons`, `OpenOptions.preview`, or
  `relate.yaml`) for `IS [NOT] BEFORE | AFTER | SAME INSTANT | SAME REPRESENTATION`
  (ADR-0467, ADR-0756), excluding `Duration` from all four chronological
  comparison operators (`null` for `BEFORE`/`AFTER`, `false` for
  `SAME INSTANT`/`SAME REPRESENTATION`), and validating plain/`RANGE`
  `USING INDEX` hints and aggregation/`ORDER BY` usage.
