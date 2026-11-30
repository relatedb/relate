### Added

- `relate import` reads vector columns: a quoted
  `"emb:vector{coordinateType:float,dimensions:768}"` header (neo4j-admin's
  spelling; `byte`, `short`, `int`, `long`, `float` or `double`, 1 to 4096
  dimensions) makes a CSV column of `;`-separated coordinates, or a Parquet
  list or fixed-size-list column of numbers, a `VECTOR` value. A wrong length,
  a non-number or an out-of-range integer is a rejected row. No vector index is
  created; run `CREATE VECTOR INDEX` afterwards.
