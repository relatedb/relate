### Fixed

- A path with a `NaN` node or relationship property no longer compares unequal
  to itself: path `=`, `<>`, and `IN` now compare entity IDs rather than
  stored property maps (REL8-3149).
