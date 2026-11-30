### Added

- Under `RELATE_PREVIEW=ontology`, `CALL dbms.listCapabilities()` lists an
  `ontology.supported.version` row: the highest Ontology Graph Spec
  version the engine accepts, today `1.1.0`, mirroring Neo4j's own
  capability entry so ontology tooling reads the same fact from either
  engine. Stores opened without the opt-in answer the same four rows as
  before.
