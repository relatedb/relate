### Fixed

- `tolower(x) = tolower(y)` (and the single-wrapped / bare-bound forms)
  compile to a fused lowercase-equality op in the node-predicate
  compiler instead of materializing both sides per row — the
  graph-benchmark two-variable filter runs ~10x faster where it engages
  (REL8-2218). Answers are unchanged everywhere, including the
  context-sensitive Unicode tails (final sigma).
