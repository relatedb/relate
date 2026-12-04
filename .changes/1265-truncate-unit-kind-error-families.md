### Fixed

- The temporal `truncate` builtins' unit-vs-kind rejections carry the
  reference engine's error codes and messages: a time-granularity unit on
  `date.truncate` — and on a date-only value under
  `datetime`/`localdatetime.truncate` — fails with GQLSTATUS `22G05` and
  live's messages (`Unit too small for truncation: <Unit>`, `Cannot
  truncate <value> to date time with a time based unit.`), a
  date-granularity unit other than `day` on `time`/`localtime.truncate`
  with `22000` (`Unit is too large to be used for truncation`) — each
  still the `TypeError` class — instead of the engine's own one-message
  `truncation unit is not supported for this temporal kind` rejection.
