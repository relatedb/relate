### Changed

- The Go client's `relate.Vector` is replaced by `relate.IntVector`
  (`DType`, `Ints`) and `relate.FloatVector` (`DType`, `Floats`): the
  coordinate family is the type, so a vector binds through the matching
  putter and a nil coordinate slice binds a zero-dimension vector.
