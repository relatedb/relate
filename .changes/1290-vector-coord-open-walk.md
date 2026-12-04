### Added

- `VectorCoords::map_coords` maps a vector's coordinates to a `Vec<R>` with one
  family dispatch per vector (the collecting form of `iter`), and an internal
  early-exit walk beside it. `Database::open` of a store holding FLOAT32 vectors
  uses both, so the open path no longer pays the per-coordinate dispatch that
  the half-width vector families introduced: a 100k-vector open retires 1.013x
  the instructions of the build before those families (it had regressed to
  1.32x). The vector codec, search, and every durable format are unchanged.

### Notes

- The dispatch-once walks also serve the durable decode's invariant check and
  the `Value::vector` constructor's, both of which ran per coordinate on the
  open path.
