### Fixed

- `SET n = null` (and any map-replacement source that evaluates to null,
  such as `properties(m)` over an unmatched optional pattern) now fails
  with a type error on a present target, like `SET n += null`, instead of
  silently clearing the target's properties.
