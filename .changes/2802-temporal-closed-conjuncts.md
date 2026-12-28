### Fixed

- A temporal constructor with invalid constant arguments in a `WHERE`
  that no row reaches now fails the statement when the filter starts, as
  `1999 / 0` already does: `date({year: 2015, month: 2, day: 30})`,
  `localdatetime({date: null, hour: 12})` and
  `datetime({timezone: 'Nope/Zone'})` raise the same error a matching
  row would, matching the reference engine's filter-start rejection.
  The statement-volatile spellings (`rand()`, `randomUUID()`, `uuid()`,
  `timestamp()`, `<kind>.realtime()`) keep lazy evaluation, and valid
  constructors answer exactly as before (ADR-1068).
