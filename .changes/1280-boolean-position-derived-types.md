### Fixed

- A `WHERE` predicate or boolean operand whose type is known before
  execution but can never be a boolean is now a compile-time error,
  matching the reference engine, even when no row reaches it:
  `WHERE size(n.name)` and `WHERE toInteger(x)` fail with
  `Type mismatch: expected Boolean but was Integer`, and arithmetic
  over a null or a property read names the operator's possible types
  (`WHERE null * 2`: `… but was Float, Integer or Duration`). A zero-row
  `MATCH` used to hide these and answer no rows. Comparisons
  (`WHERE size(n.name) > 0`) and operands whose type only a row decides
  (`WHERE n.name`, `WHERE n.x + 1`) are unchanged.
