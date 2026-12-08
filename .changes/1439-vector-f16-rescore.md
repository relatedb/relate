### Changed

- FLOAT16/BFLOAT16 vector search — the default stored vector kind — now
  rescores its exact result window in place, about 3x faster per row than the
  previous per-coordinate decode, with unchanged scores and results.
