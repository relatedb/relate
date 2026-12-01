### Fixed

- The Bolt server ignored the READ access mode: a write committed inside `session.execute_read(...)` and inside a session opened with `default_access_mode=READ`. A write, read-write or schema statement under `mode: "r"` (the `BEGIN` or auto-commit `RUN` extra) is now refused with `Neo.ClientError.Statement.AccessMode` before anything is written, as in Neo4j; `"w"` stays the default and reads are unchanged.

### Added

- Embedded Rust API: `Connection::set_access_mode(AccessMode)` arms the same engine-side refusal for any caller (default `Write` refuses nothing).
