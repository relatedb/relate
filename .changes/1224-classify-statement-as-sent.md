### Fixed

- MCP `read_cypher`/`write_cypher` and HTTP `READ` transactions: a syntax
  error in a gated statement now quotes the statement as sent, with the
  caret at the caller's own column — byte-identical to the CLI's error for
  the same statement — instead of quoting an `EXPLAIN`-prefixed text the
  caller never sent. Statements the wrapped `EXPLAIN` could never parse now
  classify correctly: `PROFILE <read>` is served by `read_cypher`,
  `PROFILE <write>` is refused as a write (and never executes), and a
  caller-typed `EXPLAIN` (`CYPHER 25 EXPLAIN …` included) classifies its
  inner statement.

### Added

- Rust API: `Connection::classify(cypher, params) -> Result<QueryResult>`
  (ADR-0773) — the access gate's classifier: the plan-derived query type,
  structured plan tree and plan-time notifications of the statement as
  sent, with parameters bound, never executed (a caller-typed `PROFILE`
  included).
