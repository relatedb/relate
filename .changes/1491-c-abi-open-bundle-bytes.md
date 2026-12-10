### Added

- `relate_database_open_bytes(ptr, len, out, error_json)` on the C ABI
  (ADR-0835): the store a `.rl` bundle's bytes carry, opened as a
  read-only view — no host file, no lock, no filesystem touch on the
  source side; writes and checkpoints fail with the engine's read-only refusal
  (kind `WriteOnReadOnlyAccessDatabase`).
- `relate_database_clone_from_bytes(ptr, len, dest, error_json)`: the
  same bytes published into a new writable store at `dest`
  (suffix-inferred format, exclusive create, failure cleanup).
