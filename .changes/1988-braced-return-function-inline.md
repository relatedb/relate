### Changed

- A local function whose braced body is one `RETURN <expr> LIMIT 1`
  (`DEFINE FUNCTION f(x) { RETURN x % 7 AS r LIMIT 1 }`) is expanded into
  the call site like the expression-bodied `= <expr>` form: a call costs
  about what the written expression costs, spends no nested-evaluation
  budget, and is no longer capped at 500,000 calls per statement. Bodies
  with another clause, a typed parameter or a non-parameter variable, and
  every procedure, run as before (ADR-0924).
