### Added

- `Database.openBytes(bytes)` on the JavaScript client (ADR-0835): the
  store a `.rl` bundle's bytes carry — a `Uint8Array`, a `Buffer` is one —
  opened as an ephemeral read-only view with no host file, no lock and no
  filesystem touch on the source side; writes and checkpoints fail
  with the engine's read-only refusal (kind `WriteOnReadOnlyAccessDatabase`).
- `Database.cloneFromBytes(bytes, dest)`: the same bytes published into a
  new writable store at `dest` (suffix-inferred format, exclusive create,
  failure cleanup) — returns no handle; `Database.open(dest)` afterwards.
