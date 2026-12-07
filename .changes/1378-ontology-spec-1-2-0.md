### Changed

- The accepted Ontology Graph Spec version rises to 1.2.0 (from 1.1.0):
  documents stamped with the 1.2.0 canonical URI are now accepted by
  `db.ontology.set` and the vault's committed ontology file; older
  released versions (1.0.0, 1.1.0) stay accepted and re-stamped to 1.2.0
  at `set`; the `ontology.supported.version` capability row reads
  `1.2.0`; and every data-source mapping entry (node, relationship,
  query) carries a `custom` map of the same null-free payload the
  document-level `custom` takes. Delivered by the `ontology-graph-spec`
  0.14.3 bump under ADR-0810 — the read-range gate reads the
  released-version list from the library, so the ceiling follows the
  crate.
