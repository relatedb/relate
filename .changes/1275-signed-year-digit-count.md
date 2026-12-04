### Fixed

- A temporal string with a signed year of more than nine digits is now
  rejected, matching the reference engine: `date('+1000000000-01-01')`
  fails with `Text cannot be parsed to a Date` (was
  `+1000000000-01-01`), and `localdatetime`/`datetime` strings with a
  far signed year fail with their own kind's text. A signed year is
  the expanded spelling — the sign plus one to nine digits, a width
  rule, not a value rule: the zero-padded `+0999999999-01-01` (ten
  digits, value in range) rejects too. The nine-digit years
  (`date('+999999999-01-01')`, the far-year range the engine supports),
  the expanded forms (`date('+10000-01-01')`) and the signed short
  spellings (`date('+999-01-01')`) are unchanged.
- The week-date spellings read their year through the same rule,
  matching the reference engine: `date('+0000002024-W01-1')` (ten
  signed digits, was `2024-01-01`) and `date('999-W01')` (an unsigned
  short year, was a year-999 week date) now fail with the same text,
  while the signed short `date('+999-W01-1')` keeps parsing — week one
  of an ISO year can begin the previous December
  (`0998-12-31`).

### Notes

- The stored-value decode seam (the WAL's tagged-JSON value form, the
  Query API typed-value codec) keeps replaying every year a write seam
  accepted: the width cap is the Cypher literal's gate, not the stored
  model's bound, so a store written by an older engine carrying a
  wider year still opens — the decode entry's documented contract, now
  stated for years the way it long was for zone ids.
