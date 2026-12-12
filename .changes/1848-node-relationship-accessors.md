### Changed

- Rust API: `relate_core::Node` and `Relationship` no longer expose
  `labels`, `rel_type` and `properties` as public fields; read them
  through `labels()`, `rel_type()` and `properties()` and build values
  with `Node::new` / `Relationship::new` (`id`, `start` and `end` stay
  public fields). Behaviour is unchanged; the Python, C, Bolt and CLI
  surfaces are unaffected (ADR-0903).
