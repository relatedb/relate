### Fixed

- `datetime('2024-02-29T10:15[UTC]')` keeps its bracketed zone id —
  rendering `2024-02-29T10:15:00Z[UTC]` — instead of collapsing it to the
  offset (`2024-02-29T10:15:00Z`), matching the reference engine; the
  whole `UTC`/`GMT`-prefixed family (`[UTC]`, `[GMT]`, `[UTC+03:00]`, …,
  and the map constructor's `timezone: 'UTC'`) renders, compares and
  travels as a named zone — so such a value never equals the `Z` it
  prints beside, and crosses Bolt as a DateTimeZoneId with its zone id; a mixed-case spelling
  canonicalizes (`utc` is `UTC`, `gmt+3` is `GMT+03:00`)
