### Added

- `Database::open_bundle_bytes(bytes, opts)` opens the store a `.rl`
  bundle's bytes carry as an ephemeral read-only view (ADR-0835): no host
  file, no lock, no filesystem touch — the snapshot loads, any in-bundle
  WAL past the checkpoint replays, writes are refused exactly like a
  read-only open, and the bytes are released once the load completes.
- `Database::clone_from_bytes(bytes, dest, opts)` clones those bytes into
  a new store with `Database::clone`'s exact destination contract
  (suffix-inferred format, exclusive create, kept or transcoded codec,
  failure cleanup).

### Removed

- `relate_storage::BundleVfs::path()` — it had no callers; the backing
  variant is the one host-vs-bytes discriminator, and the bytes form has
  no host file to name.
