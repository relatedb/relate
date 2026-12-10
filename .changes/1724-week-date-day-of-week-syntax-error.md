### Changed

- A week-date string whose day of week is outside 1..7 (`date('2026W010')`,
  `date('2026-W01-8')`, and the localdatetime/datetime spellings) is now a
  `SyntaxError`, as the reference engine classes it, where it was an
  `ArgumentError`. The map constructor's `dayOfWeek` rejection is unchanged.
  A week-date string read per row (a property or parameter) is a type
  error with the same text.
