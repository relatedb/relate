### Changed

- The Parquet checkpoint's promoted-column cap is derived from the size of
  the entity kind instead of fixed at 32 (ADR-0864): about 131 columns for
  nodes (129 for relationships) once a kind passes 250,000 rows, up to 512 for
  a small one, so a property-rich small store keeps all its dense keys as
  columns instead of leaving all but 32 in the residual column. The file
  planner sizes each file's row bound from the columns the checkpoint
  decided. A part with more than 32 promoted columns is refused with a clean
  error by an older binary; the reader now accepts up to 512.
