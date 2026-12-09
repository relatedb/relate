### Fixed

- `vector_distance` and `vector_norm` metric keywords (`DOT`, `COSINE`,
  `EUCLIDEAN`, …) no longer fail under `GROUP BY` or in aggregating
  projections.
