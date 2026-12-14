### Fixed

- Markdown vault loads now record inferred per-label key properties in the
  sidecar so implicit `NODE KEY` constraints enforce on first open and
  filenames stay stable across subsequent writes and checkpoints, and
  checkpoint-side key inference requires unique valid filename stems
  ([#1965](https://github.com/relatedb/relate/pull/1965)).
