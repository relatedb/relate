### Changed

- Full-text `SEARCH` and `db.index.fulltext.query*` now rank every query
  shape (plain terms, `AND`/`OR`/`NOT`, `property:` qualifiers, boosts,
  fuzzy, wildcard, phrases, multi-field indexes) by one streaming merge of
  the clauses' posting lists instead of building a score table per clause.
  Warm top-10 queries over common terms run several times faster at 1M
  documents and allocate nothing proportional to a posting list; results,
  scores, tie order and the `FulltextScanPostingsRead` /
  `FulltextScanDocsScored` PROFILE counters are unchanged.
  Thanks to JayYun98 for the report and the reference patch (#1797).
