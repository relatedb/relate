---
type: adr
area: infra
claim: b976e0d86fb9e7aa4b4de5d2a85478364f84e32c
date: 2026-12-22
deciders: Relate maintainers
name: 1023-graph-examples-bounds-what-it-buffers-and-judges-reference-health
status: accepted
tags:
  - ci
  - conformance
title: The graph-examples differential bounds what it buffers and judges its reference's health
REFERENCES:
  - "[[adr/0144-graph-examples-differential-suite]]"
  - "[[adr/0176-graph-examples-report-only-nightly]]"
---

# 1023: The graph-examples differential bounds what it buffers and judges its reference's health

## Context

The nightly differential ([ADR-0144](./0144-graph-examples-differential-suite.md))
was killed by the runner ("received a shutdown signal") about 15 minutes in on
33 of 46 nights. Sampling the step showed the test process growing to the
runner's 16 GB, and a per-dataset run showed one dataset (contact-tracing)
reaching 6 to 18 GB alone, in proportion to how long the harness waited on one
reference statement.

The cause is in the harness. The suite checks a `LIMIT` without `ORDER BY`
against the reference's full result set, so it runs the statement with the
`LIMIT` stripped; for an unbounded `allShortestPaths` that answer is
effectively endless. The reference worker buffered every streamed row in an
unbounded vector. A timebox abandoned the wait but not the worker, which kept
buffering. The cleanup meant to stop the reference statement (`TERMINATE
TRANSACTIONS`) had always answered HTTP 400 and was logged as "(ignored)", so
the reference kept streaming. [ADR-0176](./0176-graph-examples-report-only-nightly.md)
made inconclusive outcomes and a broken cleanup invisible by design: neither
could fail the run.

## Decision

1. **The reference answer is buffered under a byte budget** (serialized JSON,
   default 256 MiB, `RELATE_GRAPH_EXAMPLES_REFERENCE_MAX_MB`). Past it the
   stream is dropped and the statement is inconclusive (a typed
   `ReferenceError::TooLarge`), never a diff.
2. **A timebox abandons the worker's stream**, not only the wait: the worker
   stops at its next batch.
3. **The termination statement is valid** (`YIELD` after `TERMINATE
   TRANSACTIONS`), and a failed termination is counted and printed, not
   ignored.
4. **Two judgements join the run's verdict** beside the setup failures of
   ADR-0176, each with a remediation block:
   - more than one failed termination in a run fails it;
   - inconclusive statements (timebox or row budget) above 10% of the
     statements that reached the reference fail it. The nightly's share is
     about 1%.
5. **The run reports its reference health** (statements that hit the timebox,
   answers stopped at the budget, failed terminations) in the log and in
   `report.txt`.

Diffs, order-only notes and skips stay report-only, as ADR-0176 decided.

## Consequences

- Peak memory of one dataset no longer scales with the reference's wait; the
  default concurrency of 4 stays.
- A statement whose full set exceeds the budget is lost to the comparison. It
  is visible (inconclusive, with its reason in the report), and bounded by the
  10% ratchet.
- ADR-0176's "inconclusive never fails" is refined: it holds below the ratchet.

## Later references

None.
