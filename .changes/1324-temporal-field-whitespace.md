### Fixed

- A temporal string with whitespace between its fields — after a `-` or
  `:` separator, after a time kind's leading `T`, inside an offset or a
  fraction — is now rejected as `Text cannot be parsed to a <Type>` on
  `date`, `time`, `localtime`, `localdatetime` and `datetime`, as the
  reference engine does (`time('T 12:00')`, `time('12: 00')`,
  `date('2024- 02-29')` and `datetime('2024-02-29T12:00+02: 00')` used
  to parse or answer an offset error). Whitespace-free spellings are
  unchanged.
