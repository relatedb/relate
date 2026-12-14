### Changed

- A property type constraint violation now names the entity that failed and
  both types, in Neo4j's shape: ``Node(0) with label `Sensor` required the
  property `embedding` to be of type `VECTOR<FLOAT32 NOT NULL>(4)`, but was
  of type `VECTOR<FLOAT32 NOT NULL>(3)` (constraint `n`)``. Relationship
  constraints read ``Relationship(id) with type `R` …``, and creating a
  constraint over existing bad data names the first violating entity. Only
  the message changed, not the error class or what is refused.
