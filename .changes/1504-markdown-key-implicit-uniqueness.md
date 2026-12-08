### Fixed

- A markdown store now refuses a `CREATE` that duplicates a label's key
  property at write time (`ConstraintValidationFailed`), instead of
  committing it and then failing every later checkpoint. The learned key
  of each label is an implicit uniqueness constraint
  (`markdown_key_<Label>_<key>`, ADR-0841).
