### Changed

- The Parquet checkpoint decides a kind's promoted columns once per
  checkpoint from exact per-key property counts (ADR-0864) instead of decoding
  every row of every file for its schema, so the schema pass leaves the
  checkpoint's critical path: a `pokec:medium` checkpoint takes 278 ms instead
  of 493 ms and a fraud-0.5 checkpoint 298 ms instead of 405 ms, both below
  the rkyv codec on the same machine, with identical stored bytes on those
  graphs. Every file of a kind takes the same columns, and a key the store
  already promotes keeps its column down to a quarter of the rows (a new key
  needs half), so a key near the boundary no longer flips between files. The
  importer reports the same counts, so an import checkpoint still skips the
  walk. Stores written before this change open unchanged; the column cap
  stays 32 (ADR-0864).
