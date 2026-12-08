### Fixed

- A write statement inside an explicit transaction on a read-only
  database (Python `read_only=True`, `relate serve --read-only` over HTTP
  or Bolt) is now refused at the statement with
  `WriteOnReadOnlyAccessDatabase`, as in auto-commit, instead of being
  accepted, visible to later statements, and refused only at `COMMIT`.
