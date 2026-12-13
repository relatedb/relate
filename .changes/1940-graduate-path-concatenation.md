### Changed

- Path concatenation `p1 || p2` is default dialect (ADR-0919): two paths that
  share a boundary node join with the node kept once, single-node paths chain,
  and `null` propagates, with no preview opt-in — the `path-concatenation`
  preview name is gone and now fails the open as an unknown feature. `||` on
  paths is typed during semantic analysis: a decided operand outside
  `PATH, STRING or LIST` is a compile-time type mismatch, a wrong-typed
  parameter is rejected before the operator runs with a sentence naming the
  parameter, and only dynamic operands answer the runtime mismatch
  (`Expected the value to be of type … but was of type …`).
