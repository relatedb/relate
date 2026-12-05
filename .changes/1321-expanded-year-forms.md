### Fixed

- A temporal string in the year-month (`±YYYY-MM`), dashed ordinal
  (`±YYYY-DDD`), quarter (`±YYYYQn`) or year-alone (`±YYYY`) spelling
  now parses ISO 8601's expanded year at any width — a sign plus one
  to nine digits, zero-padding read as its value — on `date`,
  `localdatetime` and `datetime` bodies alike, years past chrono's
  range included (live-verified against a local Neo4j Enterprise
  2026.10.2 instance: `date('+10000-01')` answers +10000-01-01,
  `date('-216-366')` -0216-12-31, `date('-0123-01')` -0123-01-01, the
  far `date('+999999999-01')` +999999999-01-01 and
  `localdatetime('+10000-01T00:00')` +10000-01-01T00:00 there, where
  each answered `Text cannot be parsed to a Date`). The compact
  spellings now refuse their sign the way the compact week-date form
  already does: a signed digit run reads as the year-alone spelling's
  expanded year (`date('+2016366')` answers +2016366-01-01 and
  `date('+202401')` +202401-01-01 there, where this engine read the
  ordinal day 2016-12-31 and the compact year-month 2024-01-01), and
  the unsigned compact forms are unchanged. A negative year past
  chrono's range also renders at its own width:
  `toString(date('-300000-01-01'))` is `-300000-01-01`, no longer
  zero-padded to nine digits behind the sign.
