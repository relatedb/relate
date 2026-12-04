### Fixed

- Negating a float zero through a variable, parameter, property or
  parenthesized expression (`WITH 0.0 AS z RETURN -z`, `RETURN -(0.0)`)
  now answers `0.0`, as the reference engine does: unary minus is a
  subtraction from zero. A minus written on the literal (`-0.0`) still
  spells negative zero.
