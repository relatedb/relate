### Fixed

- `file()` after `LOAD CSV FROM 'file:///…'` now omits the `file:` scheme
  (`///people.csv`), matching Neo4j. Bare paths and `http(s)` URLs are
  unchanged.
