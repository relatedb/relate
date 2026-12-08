### Fixed

- `relate run <unknown>` no longer claims a first-party extension is
  available for any unresolvable name: the discovery error now names
  the two discovery verbs — `relate extension list --available` (what
  the channel carries) and `relate extension install <name>` (how to
  install one) — and still never fetches (ADR-0840).
