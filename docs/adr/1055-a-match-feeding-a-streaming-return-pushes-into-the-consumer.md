---
type: adr
area: engine
claim: eebba0378ff79b8f99c13d76880b3cce6d31ab0f
date: 2026-12-26
deciders: Relate maintainers
name: 1055-a-match-feeding-a-streaming-return-pushes-into-the-consumer
status: accepted
tags:
  - executor
  - http
  - bolt
title: a MATCH feeding a streaming RETURN pushes its rows into the batch consumer
REFERENCES:
  - "[[adr/0463-expression-allocation-budget]]"
  - "[[adr/0555-operators-stream-rows-never-accumulate]]"
  - "[[adr/0682-engine-batch-consumer]]"
  - "[[adr/0691-result-expansion-budget]]"
  - "[[adr/1010-specialisations-are-declared-switchable-and-differentially-tested]]"
  - "[[adr/1044-connection-row-cap]]"
  - "[[adr/1047-a-paged-return-streams-as-a-window]]"
---

# 1055: A MATCH feeding a streaming RETURN pushes its rows into the consumer

## Context

[ADR-0682](./0682-engine-batch-consumer.md) decision 4 commits the engine to
streaming "a plain `RETURN` after any `pass`/`page`/`expand` chain", and
[ADR-1047](./1047-a-paged-return-streams-as-a-window.md) streams a paged
terminal `RETURN` as a window. Both stream what the terminal *pulls*. A
`MATCH` is not pulled: its walk pushes rows into the consumer the dispatcher
opens ahead of the clause after it (`probe_barrier`: an aggregation fold, a
bounded sink for `ORDER BY … LIMIT` or a first-seen `DISTINCT`, or a
collector). For `MATCH … RETURN` over rows that stream no bounded sink admits,
the consumer is the collector, so the walk's whole output is held as a
`Vec<Row>` and only then re-chunked to the batch consumer.

Measured on a release `relate serve`, eight concurrent clients each reading
400k rows of four columns over the HTTP Query API (macOS RSS, idle ~184 MiB):

| source | peak |
|---|---|
| `UNWIND range(1, 400000) … RETURN …` (pulled, streams) | 184 MiB |
| `MATCH (a)-[r]->(b) RETURN …` | 887 MiB |
| the same with `LIMIT 400000` | 1193 MiB |

The streamed source adds nothing over idle, so the HTTP framing holds no
second copy; the whole rise is the `MATCH` collector.

## Decision

1. **A fourth bounded sink: the streaming sink.** When the statement's last
   part is a `MATCH` run whose barrier is a terminal `RETURN` the surface
   streams ([`streams_terminal`], ADR-1047) and the projection has the named
   form the sinks already admit (`sink_shape`: no `*`, plain, row-invariant
   bounds), the consumer `probe_barrier` opens is a sink that projects each
   offered row, applies the page window (ADR-1047) and hands the projected
   cells to the surface's batch consumer in batches of at most `BATCH_ROWS`
   (the engine row cap's flush threshold, ADR-1044). It retains one batch.
   The walk's own halting contract applies: a spent `LIMIT` (and a row cap
   reached) reports as the sink's `page_bound`, so the walk stops.
2. **`DISTINCT` streams with its seen-set, in a following slice.** A named
   `DISTINCT` terminal needs only the first-seen set of its projected rows,
   charged to the workspace (ADR-0463), and can emit each first-seen row at
   once with the page applied after the gate; no row is retained. This slice
   does not take it: the statement-level admission (`streams_terminal`) still
   excludes `DISTINCT`, and the terminal that pulls its input would need the
   same persistent seen-set to stay correct across batches. `ORDER BY`
   without a bound, aggregation, `collect` and the other declared breakers
   keep their existing consumers: they retain what the declaration says, and
   the consumer saves the second copy only.
3. **Back-pressure and cancellation are the batch hand-off.** The sink hands a
   batch to the consumer from inside the walk (the statement's worker thread,
   ADR-0682 decision 2); the call returns when the consumer has taken it and
   asked for the next. A consumer answering stop cancels the statement as it
   does for a pulled terminal. The streamed cells cross the same expansion
   check (ADR-0691).
4. **The route is one more rung, not a new fast path.** It is the same
   `RowFold` push contract the other sinks implement, opened at the same
   place, and it replaces the collector-then-rechunk for the shapes above; it
   subsumes no specialised kernel and adds no predicate compiler. The
   collector remains for `*` projections, writes, `PROFILE` and every shape
   the dispatcher does not stream.
5. **Declared and switchable (ADR-1010).** The route has an off switch, a
   test hook that runs the collected form, and a differential test requires
   identical rows, columns, summary counts and errors on and off over
   generated data, including an error in a row outside the page.

## Consequences

- Peak memory of a streamed `MATCH … RETURN` no longer grows with the row
  count; a test pins it under a small pool (the HTTP and Bolt surfaces get it
  without a change of their own, as both already hand batches to the
  consumer).
- The surfaces that collect through `query` (C ABI, Python, WASM, the CLI)
  are unchanged; a streaming entry for them is a separate decision.
- A caller that collects the answer (`query`) is bounded by the statement's
  workspace pool as before, as the streamed `UNWIND` terminal already is; the
  per-value expression cap guarded the held container the collector used to
  build, which a streamed answer no longer has, so an answer that cap refused
  and a streaming consumer takes batch by batch now streams.
- A streamed `MATCH` runs through the morsel pipeline's fold, whose stage
  columns used to start at a full batch whatever the answer. A pipeline
  seeded by an explicit id list now starts its columns at the seed count
  (a scan keeps the full batch), so a small answer does not pay a batch of
  slots per column; a column that fills past its start grows and keeps its
  size. The workspace charge stays the full-batch upper bound. The exact
  work counts of the small queries move: most allocate fewer bytes, a few
  allocate more through the growth.
- Row order and the answer are unchanged. `PROFILE` keeps the collected form
  for now, so a profiled statement's memory shape differs from an
  unprofiled one's; a later change can lift that.

## Open questions

None open.
