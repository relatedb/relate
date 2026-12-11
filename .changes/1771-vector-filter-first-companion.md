### Changed

- A filtered vector `SEARCH` served by the binary companion (a
  BINARY-quantized index, the default) now pre-filters the companion's
  estimate sweep with the filter's survivor set: a selective filter's
  cost follows the survivors instead of the whole label (≈28–106× faster
  at 1% / 0.1% selectivity on the 100k×1024 reference store, indicative).
  Results are bit-identical to the previous companion path (ADR-0893).
  `RELATE_VECTOR_FILTER_FIRST=off` restores the score-first path for both
  the exact scan and the companion.
