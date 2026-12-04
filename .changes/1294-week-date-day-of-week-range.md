### Fixed

- A week-date string's day of week outside 1..=7 (`date('2026W010')`,
  `date('2026-W01-8')`, and the `localdatetime`/`datetime` week bodies) now
  fails with the map constructors' `Invalid value for DayOfWeek (valid values
  1 - 7): N` rejection, as the reference engine does, instead of the
  unparseable-text rejection.
