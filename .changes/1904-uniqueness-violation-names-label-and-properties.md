### Changed

- A uniqueness violation now names the constraint's label and property keys
  after its name: ``ConstraintValidationFailed: `p_id` uniqueness (label `P`,
  properties `id`)``. The old prefix, the error class and the Bolt status
  code are unchanged, and no property value is shown. The Rust
  `Error::UniquenessViolation` variant gains `label` and `properties`
  fields, so a `match` that names only `name` must add `..`.
