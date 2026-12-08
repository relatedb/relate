### Changed

- FLOAT16 exact vector search and companion rescore are ~1.5x faster: the
  score kernel now widens coordinates eight at a time with the hardware
  binary16→binary32 conversion (NEON on aarch64, F16C on x86-64) instead of
  a scalar decode that does not vectorize. Scores and rankings are unchanged
  (bit-identical); the FLOAT16-vs-FLOAT32 exact-scan penalty drops from
  ~1.8x/~3.9x to ~1.2x/~1.1x (cosine/euclid).
