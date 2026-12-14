### Changed

- A vector search whose query vector has the wrong dimension for an index
  with a configured dimension now says which index and which dimensions:
  `Vector index 'emb' has a configured dimensionality of 4, but the
  provided vector has dimension 3.` It stays a `TypeError`
  (`Neo.ClientError.Statement.TypeError`); the previous text was the bare
  token `VectorIndexDimensionalityMismatch`.
