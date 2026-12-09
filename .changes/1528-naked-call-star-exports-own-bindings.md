### Fixed

- A bare `OPTIONAL CALL { … RETURN * }` (or naked `CALL { … }`) over a non-empty
  outer scope no longer rejects with `VariableAlreadyBound` on the outer variables
  it preserves: the subquery body starts closed, its `RETURN *` exports only what
  the body itself binds, and `OPTIONAL` null-pads those onto the preserved outer
  row (REL8-3139).
