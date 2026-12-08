### Changed

- The `system_ontologies` namespace, previously visible only under the
  `ontology` preview opt-in, is now hidden with or without it (ADR-0830):
  `SHOW DATABASES` lists `neo4j` and `system`, and the name resolves like
  any unknown database. The `ontology` opt-in now gates only the
  `db.ontology.*` procedures, which are unchanged. The preview-only
  `system_ontologies` constants in the Go, Java, Swift and JS clients are
  removed with it.
