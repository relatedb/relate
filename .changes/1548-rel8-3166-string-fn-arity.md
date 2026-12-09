### Fixed

- `string.indexOf`, `string.join` and `string.regexReplace` now reject a
  wrong argument count at compile time (`Too many parameters for function
  'string.indexOf'`) instead of ignoring extra arguments.
