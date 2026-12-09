### Fixed

- Vector index queries (`SEARCH` and `db.index.vector.queryNodes` /
  `queryRelationships`) now reject a query coordinate beyond the FLOAT32
  range with `ArgumentError` instead of returning results, on cosine and
  euclidean indexes alike.
