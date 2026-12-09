### Added

- `Database(bundleBytes:)` in the Swift client (ADR-0835), taking `Data`
  or `[UInt8]`: the exact contents of a `.rl` bundle — a downloaded file,
  an attachment, an in-process buffer — opened as a read-only view with
  no host file, no lock and no filesystem touch on the source side. The
  in-bundle WAL replays, writes and checkpoints refuse like a read-only
  path open, and malformed bytes are a typed error, never an empty
  database.
- `Database.clone(bundleBytes:to:)`: the same bytes published as a new
  writable store at `path` (suffix-inferred format, exclusive create,
  failure cleanup; a refused source never creates the destination).
