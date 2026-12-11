### Changed

- A filtered vector `SEARCH` (the inner `WHERE` over the index's
  `WITH [...]` properties) now pre-filters the candidate scan on those
  properties and scores only the surviving rows: a selective filter's cost
  follows the survivors instead of the whole label (≈35–80× faster at 1% /
  0.1% selectivity on the 100k×64 reference store, indicative). Results are
  unchanged. The diagnostic `RELATE_VECTOR_FILTER_FIRST=off` switch restores
  the score-everything-then-filter path (ADR-0892).
