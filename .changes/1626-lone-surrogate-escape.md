### Fixed

- A `\uXXXX` escape in a string literal that names a surrogate and is not
  half of an adjacent high-then-low pair is now one U+FFFD replacement
  character, as in Neo4j, instead of failing with `InvalidUnicodeLiteral`:
  `RETURN size('\uD83D')` returns `1`. A valid pair still names one code
  point, and a malformed escape (too few or non-hex digits) still fails.
