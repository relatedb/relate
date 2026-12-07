### Changed

- Calls to expression-bodied local functions (`DEFINE FUNCTION f(x) = <expr>`)
  now expand into the calling expression instead of running as a subquery:
  up to 21× faster per call, and they no longer count against the
  nested-evaluation budget (ADR-0813). Query-bodied functions and local
  procedures are unchanged.
