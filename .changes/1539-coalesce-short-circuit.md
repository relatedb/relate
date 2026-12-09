### Fixed

- `coalesce()` now stops at its first non-null argument, so a later argument
  that would raise an error (such as `1 / 0`) is no longer evaluated
  (REL8-3156).
