### Added

- Full-text queries (`SEARCH ... FULLTEXT INDEX`,
  `db.index.fulltext.queryNodes`, and `db.index.fulltext.queryRelationships`)
  now support Lucene grouping parentheses (`(a OR b) AND c`, `NOT (a OR b)`,
  `(a OR b)^2`), field groups (`title:(a OR b)`), and `+`/`-`/`!` clause
  modifiers (`+alpha -beta`, `+(a OR b) !c`) evaluated through the single
  streaming posting-list merge (ADR-0927). Ranges (`[a TO b]`, `{a TO b}`),
  regular expressions (`/re/`), and phrase slop (`"a b"~N`) remain syntax
  errors.
