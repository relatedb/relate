### Added

- `Database.openBytes(byte[] bundle)` on the Java client (ADR-0835): the
  store a `.rl` bundle's bytes carry, opened as a read-only view — no
  host file, no lock, no filesystem touch on the source side; writes and
  checkpoints fail with the engine's read-only refusal (kind
  `WriteOnReadOnlyAccessDatabase`).
- `Database.cloneFromBytes(byte[] bundle, String dest)`: the same bytes
  published into a new writable store at `dest` (suffix-inferred format,
  exclusive create, failure cleanup; a refused source never creates the
  destination).
