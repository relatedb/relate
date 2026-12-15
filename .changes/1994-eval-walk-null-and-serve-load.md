### Fixed

- Expression-form `shortestPath`, `allShortestPaths`, `length(shortestPath)`,
  and `EXISTS` pattern walks now short-circuit immediately on `null`-bound or
  mismatched node/relationship bindings instead of enumerating all trails on
  cyclic graphs.
- `relate serve --load SOURCE` now defaults `--database` to `:memory:`
  (ephemeral read-only open) when `--database` is omitted, matching
  `relate --load SOURCE` and `relate serve --help`.
