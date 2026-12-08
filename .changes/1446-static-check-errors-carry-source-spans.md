### Changed

- The static expression checks (operand type, coercion, temporal and
  boolean-operand mismatches, and the builtin call rules) now return their
  rejection as `Error::Located`, carrying the byte-range `Span` of the
  offending operand; the error text is unchanged. A Rust caller that
  matches `Error` variants directly reads `Error::unlocated()` first
  (ADR-0800).
