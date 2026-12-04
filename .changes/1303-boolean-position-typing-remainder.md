### Fixed

- A boolean position whose operand only a binding, an argument or an
  arithmetic pair decides is now a compile-time error, matching the
  reference engine: `WITH 1 AS x WHERE x`, `WHERE head([1])` and
  `WHERE coalesce(1, 2)` fail with `Type mismatch: expected Boolean but
  was Integer`, `WHERE n.x - n.y` names the full union (`Float,
  Integer, Duration, Date, Time, LocalTime, LocalDateTime or DateTime`),
  `WHERE 'a' * 2` answers the operand error (`expected Float, Integer
  or Duration but was String`), `MATCH (n) WHERE n` names `Node`, and a
  pattern element's `WHERE`, a comprehension's or quantifier's inner
  `WHERE`, a `CASE WHEN` and a standalone `WHEN` read the same rules. A
  zero-argument `keys()` answers its arity rejection (`Insufficient
  parameters for function 'keys'`) instead of the boolean coercion. A
  zero-row `MATCH` used to hide all of these; aggregate operands beside
  absorbing constants (`count(*) OR true`) and per-row operands keep
  their answers.
