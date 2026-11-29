### Added

- `linenumber()` and `file()` now work inside `LOAD CSV`: `linenumber()` is
  the 1-based record number (the header is line 1 under `WITH HEADERS`),
  `file()` is the source as the query spelled it, and both are `null`
  outside a `LOAD CSV`. They were listed but failed as unknown functions.
