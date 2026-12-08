### Fixed

- `relate push` no longer stops with `a SHOW CONSTRAINTS row is missing list column "properties"` on a store whose graph type declares relationship endpoints: the endpoint constraints carry no properties, are not merge keys, and are now skipped, so the push plans as it does without them.
