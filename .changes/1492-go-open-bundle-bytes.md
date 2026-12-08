### Added

- `relate.OpenBytes(bundle)` in the Go client opens the store a `.rl`
  bundle's bytes carry as an ephemeral read-only view (ADR-0835): no
  host file, no lock, no filesystem touch — the snapshot loads, any
  in-bundle WAL past the checkpoint replays, writes and checkpoints are
  refused exactly like a read-only open, and the bytes are the caller's
  again once the open returns.
- `relate.CloneFromBytes(bundle, dest)` publishes the same bytes into a
  new writable store at `dest` (suffix-inferred format, exclusive
  create, failure cleanup; a refused source never creates the
  destination).
