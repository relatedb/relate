### Fixed

- A NaN duration component (a zero duration scaled by an infinite factor,
  e.g. `duration('PT0S') * 1.0E308 * 10`) is rejected with the reference
  text `Invalid value for duration, will cause overflow. Value was NaN`,
  and an overflowing integer literal pair in a product fails ahead of the
  other operand's own failure.
