### Fixed

- Duration overflows report the reference engine's text and class (an
  `ArgumentError`, not a type error): a duration that cannot be stored
  names its lanes (`Invalid value for duration, will cause overflow.
  Value was months=…, days=…, seconds=…, nanos=…`, or the field pair the
  map and ISO spellings read); a float or divisor lane that is NaN or past
  the `long` range names the double (`Value was Infinity`,
  `Value was 1.0E20`) instead of `Can not multiply|divide duration … with
  Double(…)`; `duration + duration` and `duration - duration` past a lane
  report `Can not add|subtract duration … without causing overflow.`
- `duration * integer` multiplies each duration component exactly instead
  of through a `double`: `duration('PT0.000000001S') * 9007199254740993`
  keeps its last nanosecond (`PT2501H59M59.254740993S`). A float map folds
  its seconds as the reference does (`duration({seconds: 2.3})` is
  `PT2.299999999S`).
