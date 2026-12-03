### Fixed

- Temporal-returning builtin calls outside the constructor spellings —
  the clock spellings (`date.realtime()`, `datetime.transaction()`),
  `duration.between()` and its `in*` siblings, `datetime.fromepoch()`,
  `<kind>.truncate()` — now reject at compile time in boolean positions
  (`RETURN date.realtime() OR true` is `Type mismatch: expected Boolean
  but was Date`) and on the right of `IN` (`IN requires a list, got a
  temporal value`), as the reference server's semantic analysis does,
  instead of the absorbing-constant fold skipping the operand and
  answering `true`; a temporal value through a variable or a parameter
  keeps its runtime behavior.
