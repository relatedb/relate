### Fixed

- A vector read over Bolt 4.4 or 5.4 is the list of its coordinates again,
  not its string form, so an application that writes embeddings (for example
  with `db.create.setNodeVectorProperty`) and reads them with a Neo4j driver
  works as it did before 1.7.0. Bolt 6.0 is unchanged (ADR-1084).
