### Fixed

- WASM (and any small-stack embedder) no longer aborts with `Maximum call
  stack size exceeded` on deep variable-length traversals: the walk engine
  that serves them — a filtered or bound endpoint, `count(*)`, a bound path
  variable, quantified groups, the postfix quantifier, REPEATABLE ELEMENTS,
  predicate-filtered shortest routes — is now an explicit-stack machine,
  stack-safe at any depth the relationship count admits (Relate 1.5.0
  trapped at ~450 hops on the 16 MiB WebAssembly stack), with unchanged
  answers, row order and plans (ADR-0758).
