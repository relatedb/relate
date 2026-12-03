### Fixed

- `DATETIME` and `LOCAL DATETIME` arithmetic with a duration of more than
  about 292 years expressed in seconds (or other sub-day units) now
  returns the result instead of `temporal value out of range`, matching
  the reference engine: `datetime('2024-02-29T10:15:30+02:00') +
  duration({seconds: -63800000000})` is `0002-06-03T12:02:10+02:00`.
  Results past the supported datetime range still error.
