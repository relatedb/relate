### Fixed

- `linenumber()` and `file()` now return the current `LOAD CSV` row's line
  number and file URL inside `COLLECT`, `COUNT`, `EXISTS`, and `CALL` subquery
  bodies instead of `null`.
