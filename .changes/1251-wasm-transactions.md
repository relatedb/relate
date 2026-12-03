### Added

- The wasm package's `RelateDb` exposes the connection's explicit
  transaction: `begin()`, `commit()`, and `rollback()` (ADR-0775).
  Statements between `begin()` and the end — including a whole
  `executeScript` — run inside it: they see their own uncommitted
  writes, nothing is durable until `commit()`, and `rollback()` (or
  dropping the handle, including `reset()`) discards them. `commit()`
  returns the store's bookmark (`relate:<n>`) or `undefined` when the
  transaction committed nothing. `BEGIN`/`COMMIT`/`ROLLBACK` remain
  Cypher parse errors — the methods are the surface, as on the Python
  package and the C ABI.
