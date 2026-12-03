### Fixed

- `duration * <float>` and `duration / <float>` now match the reference
  engine bit-for-bit: each stored component scales as one `double` and
  folds through the reference's per-component cascade, so a large factor
  no longer rounds the nanosecond total
  (`duration('PT1H') * 1.0E15` is now exactly `PT1000000000000000H`) and
  fractional results reproduce the reference's last-nanosecond rounding.
