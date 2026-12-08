### Changed

- `relate import`: the vector header's `coordinateType` is optional. Omitted,
  the vector is stored as FLOAT16 — two bytes per coordinate, each coordinate
  rounded to the nearest binary16 — and a non-finite or out-of-range coordinate
  is a rejected row; declare `byte`, `short`, `int`, `long`, `float` or
  `double` for exact storage as before (ADR-0821). An integer coordinate the
  f64 form cannot denote exactly (an `i64` past 2^53) is now a rejected row
  under a float `coordinateType`, never stored rounded. The Arrow reader's legacy
  unkinded `vector-v1` marker now stores its float child under the same
  default (ADR-0772).
