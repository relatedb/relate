### Fixed

- Vector similarity scans no longer score a cosine as if the vectors were
  unrelated when their coordinates are so small that the `f32` dot product
  underflows to zero (for example a 1e-30 query against 1e-16 candidates);
  such rows now fall back to the exact computation. Orthogonal vectors at
  ordinary magnitudes are unaffected.
