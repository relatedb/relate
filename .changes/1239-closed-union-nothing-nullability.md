### Fixed

- Closed dynamic unions mixing `NOT NULL` and bottom-type members (`x IS
  :: INTEGER NOT NULL | NOTHING`) now parse and answer like their
  non-bottom members, matching the reference engine — the bottom type
  holds no values at all, not even null, so every spelling that
  simplifies to it (CIP-100: `NOTHING`, `NOTHING NOT NULL`, `NULL NOT
  NULL`) is exempt from the all-or-none `NOT NULL` rule of closed
  unions. An `ANY<...>` bracket component's members now splice into the
  outer union's component list flat (the CIP-100 flattening, done at
  parse), so the bracket spelling and the bare spelling of one type
  parse the same — `ANY<STRING NOT NULL> | INTEGER` is the mixed
  spelling it always denoted.
