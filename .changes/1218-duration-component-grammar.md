### Fixed

- A duration text with a repeated (`P1Y1Y`) or out-of-order (`P1D1Y`,
  `PT1S1M`) component, or a seconds fraction wider than the nanosecond
  resolution (`PT0.0000000001S`), is now rejected with the reference
  engine's `Text cannot be parsed to a Duration` instead of being
  summed, reordered, or silently truncated; every other malformed
  duration text answers the same message, a fractional
  datetime-style field followed by another field
  (`P2012-02-02T01.5:30`) is rejected like the numeral spelling's twin,
  and the mark-only `P.Y` no longer parses as a zero duration.
