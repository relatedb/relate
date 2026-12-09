### Added

- `vector(list, dimensions)` constructs a vector with the coordinate type
  omitted; the vector is stored at the default FLOAT16 kind and each
  coordinate rounds at ingest (ADR-0822). `vector(list, dimensions, type)`
  is unchanged.

### Changed

- `db.create.setNodeVectorProperty` and
  `db.create.setRelationshipVectorProperty` store a `VECTOR` of the default
  FLOAT16 kind instead of a `LIST<FLOAT>` property, so the neo4j-graphrag
  writer's embeddings cost two bytes per coordinate; `valueType` reports
  `VECTOR`, list indexing on the property rejects, and a plain
  `SET`/`CREATE` list write still stores a list (ADR-0822).
