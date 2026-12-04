### Fixed

- `duration.between` and its per-unit forms over two `datetime` values
  now decompose the pair on the start's local timeline instead of its
  UTC instants, matching the reference engine on DST-crossing and
  offset-shifted pairs:
  `duration.between(datetime('2026-09-25T12:00:00+02:00[Europe/Stockholm]'), datetime('2026-11-25T12:00:00+01:00[Europe/Stockholm]'))`
  is `P2M`, not `P2MT1H`, and `duration.inDays` across a spring-forward
  day counts the wall day (`P1D`, not `PT0S`). A pair in one of the
  tz-database's single-word zones (`[CET]`, `[EET]`, …) now decomposes
  at that calendar too, where it kept the start's stored offset:
  `duration.between(datetime('2026-09-25T12:00:00[CET]'), datetime('2026-11-25T12:00:00[CET]'))`
  is `P2M`, not `P2MT1H`.
