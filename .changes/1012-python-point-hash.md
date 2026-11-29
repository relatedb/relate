### Fixed

- `relate.Point` is now hashable (consistent with `==`, `-0.0` and `0.0`
  hash alike), so a point works as a dict key or set member, and
  `Relationship` supports `in` over its properties like `Node` does.
