### Fixed

- A temporal string carrying surrounding whitespace — `date(' 2024-02-29')`,
  `datetime('2024-02-29 ')`, `duration(' P1D')` — is now rejected with the
  reference engine's `Text cannot be parsed to a <Type>` instead of being
  silently trimmed and parsed, on every constructor family that takes a
  string (`date`, `datetime`, `localdatetime`, `time`, `localtime`,
  `duration`), on either side and on both; every other unparseable temporal
  text answers the same per-kind message (previously `cannot parse date
  '…'` and siblings, with `datetime('junk')` misnaming itself a
  localdatetime), while canonical spellings, map/component forms and
  interior whitespace behave exactly as before.
- Two wrongly-accepted date spellings now reject with the same message,
  matching the reference engine: a second leading sign character before
  the year (`date('++2024-01-01')` answered `2024-01-01`,
  `date('+-2024-01-01')` answered `-2024-01-01`) is not a year, and a
  fourth dash field (`date('2024-01-01-05')` answered `2024-01-01`,
  dropping the field) has no slot — the same three-field rule the
  duration grammar's date half carries; the single-sign spellings
  (`+2024-01-01`, `-2024-01-01`, `+10000-01-01`) and the three-field
  forms keep parsing.
