### Changed

- A vector stored with no declared coordinate type now defaults to FLOAT16
  instead of FLOAT32 (ADR-0772): two bytes per coordinate in memory and in the
  stored form. A declared FLOAT32, FLOAT64 or integer coordinate type is never
  narrowed, and a coordinate outside the FLOAT16 range fails with the typed
  inexact-coordinate error rather than saturating. No query input changes today
  because every current producer names its coordinate type.
