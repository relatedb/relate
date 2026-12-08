### Changed

- The first full-text `SEARCH` or `db.index.fulltext.query*` call after
  opening a store builds its corpus in parallel chunks with batched
  property reads (ADR-0832): ~3.2× faster at 300,000 indexed nodes
  (207 ms → 65 ms in a fresh process), scaling with core count.
  Warm-statement full-text costs are unchanged.
