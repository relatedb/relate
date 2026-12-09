### Fixed

- `LOAD CSV` reads an empty unquoted field (`7,,9`) as `null` instead of
  the empty string, in list rows and `WITH HEADERS` map rows alike, so
  `IS NULL` holds on it; a quoted empty field (`""`) stays `''`.
