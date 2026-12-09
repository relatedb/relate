### Fixed

- Cosine vector index queries (`SEARCH` and `db.index.vector.queryNodes` /
  `queryRelationships`) now reject zero query vectors and non-finite
  coordinates or L2 norms with `ArgumentError` instead of returning zero rows;
  Euclidean vector index queries still accept zero query vectors.
