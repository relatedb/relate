### Added

- `relate query --classify "<statement>"` classifies each statement through
  `Connection::classify` (ADR-0773) instead of executing it — the plan-derived
  query type, structured plan tree and plan-time notifications of the
  statement as typed, rendered exactly like an `EXPLAIN` run's result. The
  machine modes (`json`, `jsonl`, `envelope`, `toon`) carry the
  classification as a new `queryType` key beside the plan on every
  plan-carrying result (`EXPLAIN`/`PROFILE` included); a `--classify` run of
  a `PROFILE`-prefixed write reports the write and leaves the graph
  untouched, and a statement that cannot be planned fails with the same text
  and exit code a plain run reports. The flag is scoped to the `query` verb:
  the bare path-first form rejects it as an unknown flag (exit 2).
