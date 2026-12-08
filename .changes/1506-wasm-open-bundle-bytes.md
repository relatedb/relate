### Added

- WASM: `RelateDb.openBundle(bytes)` opens a `.rl` bundle's bytes as an
  ephemeral read-only view (ADR-0836) — the host owns the `fetch()`, the
  engine parses the container in memory with no OPFS pool; writes and
  `reset` refuse with the read-only refusal, and commits past the
  bundle's last checkpoint replay.
- WASM: `await RelateDb.cloneBundle(bytes, "opfs://name")` clones the
  bytes into a writable OPFS store and returns its handle, opened in the
  codec the clone published; the destination pool must be empty (the
  exclusive create), and a failed publish or open empties it back.
- Rust: `Database::clone_from_bytes_into_vfs(bytes, dest, opts)` is the
  clone-from-bytes grammar with a caller-supplied `Vfs` destination, and
  `Database::open_bundle_bytes` now compiles on wasm32 (ADR-0836). A
  wasm32 build decodes bundles whose checkpoint is JSON or Markdown, or
  none yet; a Parquet-checkpoint bundle refuses with a browser-specific
  hint naming the fix — `parquet snapshot codec is not compiled into
  this build (the browser (wasm32) build reads JSON or Markdown
  checkpoints only — republish the bundle with \`relate clone
  --to-snapshot-format json SOURCE DEST.rl\`)` — where the native
  no-parquet build keeps its `enable the "parquet" feature` text.
