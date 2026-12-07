### Fixed

- Pattern-position negated labels now use range-index seeks: a MATCH
  node pattern like `(x:Cell&!Symbol {id: …})` seeks the positive
  labels' index and filters the full label expression per candidate,
  matching the plan and cost of the WHERE spelling (`WHERE NOT
  x:Symbol`) — previously it scanned every node (72,000 db hits vs 2
  at 3,000 indexed nodes). PROFILE narrates the seek
  (`NodeIndexSeek` / `NodeByLabelSeek` with the residual filter
  detail) instead of a fused `NodeByLabelScan`. Bare negation
  (`!Symbol`) and top-level disjunction (`A|B`) keep today's plans;
  write-side rejection of negated label expressions is unchanged.
