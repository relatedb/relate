### Changed

- The in-memory graph shrinks for property-heavy stores: the engine's
  `Value` is 32 bytes (was 48) with the temporal and point variants boxed
  (ADR-0904), so every property slot and relationship payload costs 16
  bytes less — on a 5.4M-node StackOverflow store, steady memory after
  open drops from 10.8 GB to 9.0 GB. No wire-protocol or storage-format
  change; existing stores and clients are unaffected. Rust embedders
  constructing `Value::Temporal`/`Value::Point` directly move to the new
  `Value::temporal`/`Value::point` constructors.
