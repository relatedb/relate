### Changed

- `WriteBeforeCallInTransactions` errors now name the offending write clause,
  state the two remedies (run the write as a separate statement first or move
  it inside the subquery), and carry the write clause's resolved `line`,
  `column`, and `offset` across WASM, CLI, Bolt, HTTP, C ABI, and language
  clients (ADR-0921).
