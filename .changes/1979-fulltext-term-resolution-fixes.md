### Fixed

- Full-text phrase queries no longer match across the elements of a string
  list when stop words leave a position gap as wide as the gap between
  elements (an `english` phrase with 100 removed stop words used to match two
  separate tags). A `SEARCH ... SCORE AS s ... WHERE` predicate whose body
  binds a local variable named like the score alias no longer counts as a
  score read, and a bare map selector `n{s}` now reads the score instead of
  failing with `UndefinedVariable`.

### Changed

- Full-text term resolution no longer scales with unrelated data: `term~0`
  is one dictionary probe, and an AND with a required clause nothing can
  satisfy reads no posting list.
