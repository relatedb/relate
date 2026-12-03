### Fixed

- The temporal `truncate` builtins (`date`, `localdatetime`, `datetime`,
  `localtime`, `time`) now accept exactly Neo4j's unit names, spelled
  case-sensitively: `'nanosecond'`, case variants such as `'Year'` or
  `'weekyear'`, and unknown names fail with
  `UnsupportedTemporalUnit: Unsupported unit: <name>` (GQLSTATUS
  `50N00`), matching Neo4j. Previously `'nanosecond'` truncated to the
  value itself, case variants were accepted, and unknown names failed
  with `type error: unknown truncate unit`. The supported units —
  `millennium`, `century`, `decade`, `year`, `weekYear`, `quarter`,
  `month`, `week`, `day`, `hour`, `minute`, `second`, `millisecond`,
  `microsecond` — behave as before.
