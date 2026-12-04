### Fixed

- A temporal string with an unsigned year of fewer than four digits is
  now rejected, matching the reference engine: `date('999-01-01')`
  fails with `Text cannot be parsed to a Date` (was `0999-01-01`), and
  the `localdatetime`/`datetime` strings fail with their own kind's
  text. Years 0000-9999 are four digits; a year outside that range
  keeps its sign (`+10000-01-01`), and the signed short spelling
  (`+999-01-01`) still parses.
- A `+`-prefixed month or day field in a date string is now rejected
  (`date('2024-+1-01')` was read as 2024-01-01), matching the reference
  engine; unsigned month and day fields of any digit count are
  unchanged.
