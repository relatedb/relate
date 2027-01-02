### Changed

- **Breaking:** the ontology document gate moves to Ontology Graph Spec
  3.1.0. The spec removed nine property type tokens — `LIST<ANY>`,
  `FLOAT32`, `LIST<FLOAT32>`, `INTEGER8`, `INTEGER16`, `INTEGER32` and
  the `LIST<…>` forms of the three integers — and added `LIST<UUID>`, so
  the closed vocabulary is 31 tokens. A document that declares a removed
  token is now refused: `db.ontology.set` refuses it in a document
  stamped with a current `schema` URI, and the facade's direct set
  refuses it whatever the URI. `db.ontology.set` still reads a document
  stamped with an older released URI and rewrites the token to its
  closest remaining type (`INTEGER32` to `INTEGER`, `FLOAT32` to
  `FLOAT`, `LIST<ANY>` to `ANY`). Declare `FLOAT`, `INTEGER`,
  `LIST<FLOAT>`, `LIST<INTEGER>` or `ANY` instead. The `VECTOR<…>`
  coordinate types are unchanged. A `schema` URI with surrounding
  whitespace is no longer tolerated (ADR-NNNN).
