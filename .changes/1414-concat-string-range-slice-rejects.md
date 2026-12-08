### Fixed

- A range slice over a `||` of two string literals (`('a' || 'b')[1..]`)
  is now the compile-time type mismatch, like `'ab'[1..]`, instead of
  answering a substring.
