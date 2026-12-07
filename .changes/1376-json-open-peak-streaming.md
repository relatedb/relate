### Changed

- Opening a JSON-snapshot store now streams the rows into bounded install
  slices instead of materializing the parsed snapshot and the decoded rows
  over again (ADR-0555, ADR-0664). The transient memory an open holds beyond
  the snapshot's own bytes is a fixed slice budget rather than a multiple of
  the store: on a 7.2 MB checkpoint the real per-open transient drops from
  22.5 MB to 11.7 MB, and the memory a host needs while re-opening many
  tenant stores concurrently nearly halves (the ADR-0664 open-churn gate's
  ratio drops from ~2.0x to ~1.6x the held state). `Database::open_peak_transient_bytes`
  now reports the real budget — the snapshot text and the staged slices are
  charged to the open's transient tracker. The JSON write format is
  unchanged, byte for byte.
