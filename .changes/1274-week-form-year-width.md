### Fixed

- A temporal string in the week or week-date form whose unsigned year
  is not four digits is now rejected, matching the reference engine:
  `date('10000-W01')` and `date('10000W011')` fail with `Text cannot
  be parsed to a Date` (was `+10000-01-03`), `date('999-W01')` fails
  too (was `0998-12-31`), and the `localdatetime`/`datetime` week
  bodies fail with their own kind's text. Four-digit week years parse
  as before, and a year outside 0000-9999 keeps its sign
  (`+10000-W01`).
- Negative week years now parse as the reference engine parses them:
  `date('-0001-W01')` answers `-0001-01-04` and `date('-999-W01')`
  answers `-1000-12-29` (both were `Text cannot be parsed to a Date`
  — the week reader's split dropped the leading sign before the year
  parse could see it).
- The week tail's shape is validated as the reference engine validates
  it: a week of one or two digits plus an optional one-digit
  day-of-week. A three-digit dashed week (`2026-W011`, was silently
  read as week 11), a two-digit day (`2026-W01-01`), a four-digit
  compact tail (`2026W0101`), a dangling separator (`2026-W01-`) and
  a third field (`2026-W01-1-2`) are now rejections — each was either
  silently accepted (the malformed day became Monday, later fields
  were dropped) or misread. The one-digit week (`2026W1`) keeps
  parsing, as the reference engine accepts it.
- A day-of-week outside 1-7 in a week-date string (`2026-W1-8`,
  `2026W010`) is now rejected instead of silently wrapped through the
  weekday map (day 8 read as Monday, day 0 as Sunday); the reference
  engine rejects the same shapes with its invalid-argument error. A
  signed week field (`2026W+1`, which the integer parse alone would
  have admitted as week 1) is rejected too, matching the reference.
