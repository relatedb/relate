### Changed

- `db.ontology.apply`'s `skipped` column (under the `ontology` preview
  opt-in) now answers one map per skipped part — `element` (the ontology
  entry id), `property` (the property id, `null` for element-level
  reports), `kind` (`NOT_REPRESENTABLE_TYPE`, `NO_EQUIVALENT`,
  `EMPTY_ELEMENT` or `AMBIGUOUS_RELATIONSHIP_TYPE`) and `message` —
  instead of a list of message strings; the messages, their ordering and
  the apply semantics are unchanged (ADR-0826).
