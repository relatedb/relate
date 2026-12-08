### Added

- `RelateDatabase.OpenBytes(bytes)` on the .NET client (ADR-0835): the
  store a `.rl` bundle's bytes carry, opened as a read-only view — no
  host file, no lock, no filesystem touch on the source side; writes and
  checkpoints fail like a read-only open. Accepts `ReadOnlySpan<byte>` and
  `byte[]` forms (`ReadOnlyMemory<byte>` on the async twins).
- `RelateDatabase.CloneFromBytes(bytes, destination)`: the same bytes
  published into a new writable store (suffix-inferred format, exclusive
  create, failure cleanup); open the destination with `Open`.
