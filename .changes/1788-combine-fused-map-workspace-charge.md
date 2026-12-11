### Fixed

- A hybrid-search `COMBINE` whose fused set exceeds the store's
  `concurrent-logical-workspace-limit` now fails with the typed
  `concurrent-logical-workspace-limit` error instead of running uncharged;
  results are unchanged whenever the charge fits (ADR-0463).
