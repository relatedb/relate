### Changed

- Self-closing 2-cycle `MorselPipeline` patterns now intersect each start node's
  sorted adjacencies once via CSR intersection, and `expand_into` closing edges
  across all cycle lengths skip redundant target label checks and memos.
