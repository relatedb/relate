### Changed

- A product carrying number literals now evaluates the way the reference
  engine does: the literals multiply together first and the other operand
  by their product last (ADR-0779). `WITH 0.0 AS x RETURN x * 1.0E308 * 10`
  answers `NaN` (was `0.0`), `x * 0.2 * 0.3` answers `0.006` for `x = 0.1`,
  an overflowing integer literal pair fails whatever it multiplies, and
  `duration('PT0S') * 1.0E308 * 10` is rejected. Sums, differences and
  quotients keep their written order.
