### Added

- Ontology Graph Spec 2.0.0 tool catalog (`OntologyToolCatalog`,
  `Database::ontology_tool_catalog()`, `Database::ontology_revision()`) with
  set-time validation and `WARNING`/`SCHEMA` query notifications on
  `db.ontology.set` (ADR-0912): reserved built-in MCP tool names are rejected
  before commit, while invalid tool Cypher, mutating `CANONICAL_READ_QUERY`
  tools, parameter mismatches, name collisions, and sanitized/truncated names
  emit query notifications without rejecting valid spec documents.
