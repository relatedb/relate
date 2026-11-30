### Added

- `PROFILE` of a vector `SEARCH` (and `db.index.vector.queryNodes`) now reports which path answered it: `VectorScanMatrix` and `VectorScanValue` count the scans the packed matrix and the `Value` scan each served, on the operator that ran them (`ClauseMetrics::vector_scan` in Rust).
