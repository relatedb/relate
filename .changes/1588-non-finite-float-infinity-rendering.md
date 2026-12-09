### Changed

- Non-finite floats now render as `Infinity` and `-Infinity` (JSON strings
  `"Infinity"` and `"-Infinity"`) instead of `Inf` and `-Inf` across
  `CypherValue::Display`, canonical JSON wire output, and all CLI output
  modes, matching `toString()` and HTTP Query API v2 (ADR-0858).
