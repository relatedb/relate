### Changed

- FLOAT16 vector search is now faster than FLOAT32 on the exact scan: the
  bulk scan accumulates in 32-bit floats, and on ARM CPUs with FEAT_FHM a
  FLOAT16 cosine query uses the widening multiply-accumulate. Scores still
  round to `f32` and are within a bounded error of the exactly computed
  value; the default binary-companion rerank still returns exact scores.
  FLOAT32 euclidean scans also improve.
