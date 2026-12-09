### Fixed

- Vector `SEARCH` queries with a row-invariant query vector whose dimensionality does not match the target vector index now fail with `VectorIndexDimensionalityMismatch` (`22N38`) even when upstream input is empty, `LIMIT 0` short-circuits, or a pre-bound entity is `null`.
