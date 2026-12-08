### Changed

- Wide-column Parquet checkpoints promote uniform vector properties
  `(coord, family, dim)` to typed Parquet `FixedSizeList` columns with
  primitive Arrow coordinate child arrays, instead of serializing them as
  base64-encoded packed buffers in the residual JSON column. Storage
  manifest version is bumped from 7 to 9 for single-file checkpoints and
  from 8 to 10 for multi-file wide format checkpoints, with automatic
  forward migration from v7/v8 stores on open (ADR-0818).
