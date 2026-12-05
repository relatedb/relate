### Removed

- The packed `f32` vector matrix is deleted (ADR-0786). A `NONE`- or
  `SCALAR`-quantized vector index — and a `BINARY` one the RaBitQ companion
  declines — answers `SEARCH` with the exact `Value` scan, within about 1.4x
  of the deleted matrix's p50 while resident memory drops by the matrix's
  second copy of the vectors (about 404 MiB at 100,000 x 1024). `PROFILE` and
  the `relate.plan/v1` document report the vector-scan group as `{value_scan,
  companion}`; the `VectorScanMatrix` wire arg and the `matrix` plan key are
  gone. `RELATE_VECTOR_COMPANION=off` now selects the exact scan for every
  index.
