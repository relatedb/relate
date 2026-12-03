### Added

- Statement classification without execution on every client surface
  (ADR-0773, ADR-0774): plan a statement **as sent** — parameters bound,
  nothing executed — and read the plan-derived query type, the structured
  plan and the plan-time notifications. A caller-typed `PROFILE`
  classifies as the statement it wraps and never runs; a syntax error
  echoes the caller's own statement (no injected `EXPLAIN` prefix),
  byte-identical to the plain run's report. New entry points:
  `relate_classify_params` (C ABI), `Connection.classify` and native
  `Database.classify` (Python), `RelateDb.classify` (WASM, its envelope
  carrying `queryType`), `classify` / `classifyAsync` (JavaScript),
  `Connection.classify` (Java), `Classify` / `ClassifyParams` (Go),
  `Connection.classify(_:_:)` (Swift) and `Classify` / `ClassifyAsync`
  (.NET).
