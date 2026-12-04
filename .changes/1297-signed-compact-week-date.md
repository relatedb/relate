### Fixed

- A temporal string in the compact week-date form (a day-of-week
  digit present) carrying a signed year is now rejected, matching the
  reference engine's week grammar, which rejects the sign on that
  spelling entirely (live-verified against a local Neo4j Enterprise
  2026.10.2 instance: `date('+2026W011')`, `date('-0001W011')`,
  `date('+10000W011')` and `date('+2015W011')` all answer its
  unparseable-text rejection there, and the far week-alone
  `date('+10000W01')` answers `+10000-01-03`): `date('+2026W011')`
  and `date('-0001W011')` fail with `Text cannot be parsed to a Date`
  (was the week's date, e.g. `2025-12-29`), and the
  `localdatetime`/`datetime` week bodies fail with their own kind's
  text. The sibling spellings keep the sign as before: the dashed
  form (`+2024-W01-1`, `-0001-W01`) and the compact week-alone form
  (`+0999W01`, `-0001W01`, `+10000W01`), and every unsigned week
  spelling is unchanged.
