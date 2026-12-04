### Fixed

- A temporal string with whitespace against the date-time designator or the
  zone tail — `localdatetime('2024-02-29 T10:15')`,
  `datetime('2024-02-29T 10:15Z')`, `datetime('2024-02-29 Z')`,
  `datetime('2024-02-29 +01:00')`, `datetime('2024-02-29 [Europe/Stockholm]')`
  — is now rejected with the reference engine's `Text cannot be parsed to a
  <Type>` instead of being silently trimmed and parsed, on both datetime
  kinds, either separator case, before and after the designator and against
  the zone designator, a numeric offset or a bracketed zone name; canonical
  spellings, field-interior whitespace (`date('2024- 02-29')`,
  `localtime('12: 00')`) and the surrounding-whitespace rejection of the
  earlier fix are unchanged.
