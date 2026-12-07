### Added

- Fulltext queries (`SEARCH ... FULLTEXT INDEX`,
  `db.index.fulltext.queryNodes`, `db.index.fulltext.queryRelationships`) now
  support exact phrase terms (`"multi word"`, `field:"multi word"^2`) matching
  adjacent tokens within a single indexed field, preserving English stop-word
  position gaps and string-list element boundaries, and support backslash
  escaping of every Lucene query-syntax character (`+ - ! ( ) { } [ ] ^ " ~ * ?
  : \ /`) while keeping unquoted escaped multi-token words as ordinary OR
  terms. Syntax errors now name the exact offending character in backticks with
  an escape or quote hint (ADR-0805).
