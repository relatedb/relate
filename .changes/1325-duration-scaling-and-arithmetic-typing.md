### Fixed

- Arithmetic operands are typed at compile time wherever they are
  written: `WITH 'a' AS s RETURN s * 2` (and `-`, `/`, `%`, `^`, in a
  projection, `SET` value, comprehension or `CASE` branch) is a
  `Type mismatch` syntax error even when no row reaches it, ahead of
  any run-time failure such as an overflowing literal pair.
- `duration / n` divides each duration component (as the reference
  engine does) instead of multiplying by the reciprocal:
  `duration('PT0.000000049S') / 49` is `PT0.000000001S`, not `PT0S`. A
  float zero divisor is no longer a division by zero of its own.
- A scaled duration component out of range reports `Can not multiply
  duration P1M with Double(Infinity) without causing overflow.` (or
  `divide`, naming the factor) instead of `temporal value out of range`.
