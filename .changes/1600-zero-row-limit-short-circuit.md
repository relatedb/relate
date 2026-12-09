### Fixed

- Side-effect-free read prefixes before `LIMIT 0` (including intermediate
  `WITH ... LIMIT 0` barriers) now short-circuit instead of expanding
  exponential path traversals, while preserving static/bound validation errors
  and earlier write side effects.
