### Fixed

- `SEARCH ... LIMIT <var>` / `SKIP <var>` now enforces the `RETURN`/`WITH`
  page-bounds rule (ADR-1043): any variable reference or graph pattern in a
  window bound is rejected at validation with `NonConstantExpression`
  (42N28) — previously only pattern variables were refused, and incoming
  `WITH`/`VALUE` names were admitted and executed per input row. Literals,
  constant expressions and `$param` bounds work as before.
