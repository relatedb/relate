### Added

- A writable Python connection can run a statement or a transaction read-only: `execute(query, params, read_only=True)` and `begin(read_only=True)` refuse a write at admission with `OperationalError` (`kind == "AccessMode"`) and write nothing. Rust gains `Connection::with_read_only` and `begin_read_only`. Arming only narrows the connection's mode (ADR-0887).
