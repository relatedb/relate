### Changed

- The accepted Ontology Graph Spec version rises to 2.0.0 (from 1.2.0):
  documents stamped with the 2.0.0 canonical URI are now accepted by
  `db.ontology.set` and the vault's committed ontology file, the
  `ontology.supported.version` capability row reads `2.0.0`, and every
  extension envelope (document, node, relationship) accepts a `tools`
  map of declared tool entries while data-source mappings identify by
  properties or columns, with relationship endpoints identified by
  column mappings. One member is **removed** by 2.0.0: the property
  display `name` — a document still carrying it is refused by the Rust
  facade's direct set (`Database::commit_ontology_set`, the structural
  gate), while `db.ontology.set` accepts it and drops the member (the
  codec's decode): the stored form never carries property `name`s, and
  a property's database name is its id — the apply skip report's
  property name cell now always carries the id. Older released versions (1.0.0, 1.1.0, 1.2.0) remain
  accepted and re-stamped. Delivered by the `ontology-graph-spec`
  2.0.0 bump under ADR-0874.
