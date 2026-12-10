### Fixed

- `range()` with a bound saturated by ±Infinity or an INTEGER limit that
  runs away from its end bound, such as `range(1, -Infinity)`, now returns
  `[]` instead of raising `integer out of range`. A non-empty range whose
  size exceeds INTEGER still raises it.
