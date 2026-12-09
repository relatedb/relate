### Fixed

- `toString()`, `toStringOrNull()`, `toStringList()`, interpolated
  strings, and bare vector display now spell 64-bit vector coordinate
  widths explicitly as `INTEGER64` and `FLOAT64` (matching Neo4j) instead
  of `INTEGER` and `FLOAT` (e.g.
  `toString(vector([1, 2, 3], 3, INTEGER))` →
  `"vector([1, 2, 3], 3, INTEGER64)"`). Explicit smaller widths
  (`INTEGER8`, `INTEGER16`, `INTEGER32`, `FLOAT32`), `valueType()`, and
  wire/recording encodings are unchanged.
