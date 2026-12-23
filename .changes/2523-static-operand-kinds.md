### Fixed

- An `IN` right operand, a `=~` operand, or a subscript base or index that is a variable or a bound parameter of a statically known wrong type (`WITH true AS a RETURN 0 IN a`, `WITH 1 AS a RETURN a[0]`) now fails at plan time with the type mismatch error, including under `EXPLAIN` and over zero rows, instead of answering null or failing only when a row reaches it. Literal operands are unchanged.
