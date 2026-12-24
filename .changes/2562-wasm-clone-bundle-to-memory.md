### Added

- `RelateDb.cloneBundleToMemory(bytes, preview?, options?)` in `@relate/relate-wasm` clones a `.rl` bundle's bytes into a writable in-memory database, synchronously and with no OPFS or worker. Handles cloned from one buffer are independent, the bytes are never written, and the bundle's constraints and indexes stay live. The loaded graph counts toward `logicalGraphSizeLimit` (the load is not refused; a write past it is), `reset()` leaves an empty store, and the input rules are `openBundle`'s (ADR-0952).
