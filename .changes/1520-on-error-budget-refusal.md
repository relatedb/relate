### Fixed

- `CALL … IN TRANSACTIONS … ON ERROR BREAK` and `ON ERROR CONTINUE` no longer
  absorb the per-statement `NestedEvaluationBudgetExceeded` refusal: a loop
  that exhausts the budget now fails with it instead of ending normally with a
  truncated result.
