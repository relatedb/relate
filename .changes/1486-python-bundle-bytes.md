### Added

- Python: `relate.Database.open_bytes(data)` opens the store a `.rl`
  bundle's bytes carry as an ephemeral read-only view (ADR-0835) —
  `bytes`/`bytearray`, no host file, no lock, no filesystem touch; the
  in-bundle WAL replays, writes refuse exactly like a read-only open,
  and `reset()` raises `NotSupportedError` because the bytes are
  released once the store is loaded. A malformed bundle raises the
  engine's storage error, never an empty database.
- Python: `relate.Database.clone_from_bytes(data, dest,
  to_snapshot_format=None)` clones those bytes into a new store
  (exclusive create, suffix-inferred format, kept or transcoded codec),
  opened writable afterwards with `relate.connect(dest)`.
