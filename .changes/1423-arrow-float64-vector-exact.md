### Fixed

- Arrow vector export no longer silently rounds an integer coordinate that
  does not survive the `i64` to `f64` widening (past 2^53) under a FLOAT64
  vector column: the write now fails with the typed inexact-coordinate
  error, matching FLOAT16/BFLOAT16/FLOAT32, instead of writing a different
  value.
