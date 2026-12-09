### Fixed

- `LOAD CSV` now drops a UTF-8 byte-order mark at the start of a local or
  remote CSV source, so the first header or field no longer carries
  `\u{FEFF}` and `WITH HEADERS` lookups of the first column no longer
  answer `null`.
