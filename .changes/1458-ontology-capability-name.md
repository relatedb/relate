### Changed

- Under the `ontology` preview opt-in, the `dbms.listCapabilities`
  row `ontology.supported.version` is renamed `ontology.supported_version`
  — the reference engine's final spelling of the entry, so ontology
  tooling reads the same name from either engine; the value (the
  highest accepted Ontology Graph Spec version) is unchanged
  (ADR-0741).
