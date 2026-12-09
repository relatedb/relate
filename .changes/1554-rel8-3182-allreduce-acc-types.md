### Fixed

- `allReduce()` with a statically known accumulator and reduction step of
  incompatible types (`allReduce(r = 1, x IN [] | 1.5, false)`) is now a
  compile-time type mismatch, even over an empty list, instead of
  answering `true`.
