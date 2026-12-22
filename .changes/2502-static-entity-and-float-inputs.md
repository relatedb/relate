### Fixed

- `id()`, `elementId()`, `keys()` and `toFloat()` called with an argument of a statically known wrong type now fail at plan time with the type mismatch error, including in an untaken branch, over zero rows and under `EXPLAIN`, instead of failing only when a row reaches the call. `keys()` over a null-returning date constructor is now the same mismatch (it answered null).
