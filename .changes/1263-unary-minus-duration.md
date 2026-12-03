### Fixed

- Unary `-` on a temporal value is now the typed mismatch the reference
  engine reports (`Type mismatch: expected Float or Integer but was
  <Kind>`) instead of returning a negated duration: `RETURN
  -duration('P1D')` fails at compile time for the temporal-returning
  builtin spellings (a duration, and the other temporal kinds alike) and
  per row for dynamically typed operands (a variable, a bound parameter,
  a subscript). Binary `duration - duration`, unary `+duration('P1D')`,
  and negation on numbers are unchanged.
