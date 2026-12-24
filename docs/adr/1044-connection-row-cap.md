---
type: adr
area: api
claim: 1fa8fc96e25d72a835f285fde1a8b24b204bde35
date: 2026-12-24
deciders: Relate maintainers
name: 1044-connection-row-cap
status: accepted
tags:
  - api
  - rust
  - streaming
  - memory
title: Connection-scoped engine row cap with early streaming stop and truncation flag
REFERENCES:
  - "[[adr/0555-operators-stream-rows-never-accumulate]]"
  - "[[adr/0682-engine-batch-consumer]]"
  - "[[adr/0692-statement-timeout]]"
---

# ADR-1044: Connection-scoped engine row cap with early streaming stop and truncation flag

## Context

An application embedding Relate through the `relate` Rust crate could
bound statement wall-clock time ([ADR-0692](./0692-statement-timeout.md),
`Connection::set_statement_timeout`) and cancel cooperatively
(`CancelToken`), or write a custom `Connection::query_streaming`
consumer ([ADR-0682](./0682-engine-batch-consumer.md)) — where
returning `BatchFlow::Stop` cancels the statement with
`Error::Cancelled` instead of returning a truncated `QueryResult`.
There was no connection-level row cap: calling `conn.query(...)` on a
runaway read produced and buffered every row in memory before the caller
could trim them.

## Decision

1. **Additive connection API (mirroring `set_statement_timeout`).**
   Add two methods on `relate::Connection`:
   - `pub fn set_max_rows(&mut self, limit: Option<usize>)` — sets the
     per-statement row cap for every following statement on this
     connection. `None` (the default) is uncapped; `Some(n)` keeps at
     most `n` rows (`Some(0)` keeps zero rows and marks `truncated()`
     when at least one row is produced).
   - `pub fn max_rows(&self) -> Option<usize>` — returns the active row
     cap.

2. **Additive truncation indicator on `QueryResult`.**
   Add a private `truncated: bool` field to `QueryResult` (which already
   holds private fields, so the change is strictly semver-additive) and
   a public accessor:
   - `pub fn truncated(&self) -> bool` — `true` if and only if the
     statement produced at least one row beyond `max_rows` (i.e. a
     `(limit + 1)`-th row arrived). A statement that produces `<= limit`
     rows, including *exactly* `limit` rows, reports `truncated() == false`.
   - The number of kept rows is `result.rows.len()` for collecting calls
     (`query`, `query_with_params`, `query_with_params_cancellable`,
     `query_staged`), and the count delivered to the callback for
     `query_streaming` / `query_streaming_staged`.

3. **Early stop inside the streaming executor (`StreamSink`).**
   - `StreamSink` (`relate-executor/src/consumer.rs`) gains
     `StreamSink::with_row_cap(consumer, row_cap)` and `truncated() -> bool`,
     plus an internal `SinkStep::{Continue, CapReached, Cancelled}` returned
     by `batch_step`.
   - Public `BatchFlow` (`Continue | Stop`) is unchanged.
   - Streaming terminals (`exec/project.rs::stream_terminal_return` and
     `physical/exec.rs::execute_physical_read`) stop pulling from the
     input stream on `SinkStep::CapReached` and return `Ok(QueryResult)`
     with columns, stats, timings, and metadata intact — bounding peak
     result memory to `O(min(cap, BATCH_ROWS))` on the physical scan path
     and `O(BATCH_ROWS)` on the clause-streaming terminal rather than the
     full uncapped result. `execute_physical_read` flushes at
     `sink.flush_threshold()` (`BATCH_ROWS.min(cap.saturating_add(1))`) so
     small caps stop immediately without buffering a full 1,024-row batch.
   - Non-streaming statements (writes, `EXPLAIN`, catalog commands,
     `UNION`, breakers such as `ORDER BY`/`GROUP BY`/`DISTINCT`,
     explicit-transaction statements, `PROFILE`) run to completion (so
     writes never commit partially), then trim their delivered rows to
     `cap` and mark `truncated() == true` when rows were dropped.

## Alternatives considered

- **Make `BatchFlow::Stop` return `Ok(QueryResult)` instead of
  `Err(Error::Cancelled)`.** Rejected: breaking change to ADR-0682's
  documented cancellation contract for `query_streaming`.
- **Add a `BatchFlow::CapReached` variant to the public `BatchFlow`
  enum.** Rejected: `BatchFlow` is a public exhaustive enum; adding a
  variant would be a semver-breaking change across callers.
- **Trim `result.rows` only after `query_collecting` finishes.**
  Rejected: fails the core requirement of bounding memory on runaway
  streaming results.

## Consequences

- Embedding applications can set `conn.set_max_rows(Some(n))` as a
  memory guardrail for ad hoc reads and inspect `result.truncated()` and
  `result.rows.len()`.
- Zero breaking changes to public types, signatures, or wire envelopes.
- Existing surfaces (CLI `--max-rows`, MCP `result_cap`) remain
  unchanged and can adopt `set_max_rows` incrementally if desired.
