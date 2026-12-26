---
type: adr
area: engine
claim: 5651f5c864e699bf4505d0bc852e30d289a7b128
date: 2026-12-25
deciders: Relate maintainers
name: 1047-a-paged-return-streams-as-a-window
status: accepted
tags:
  - executor
  - http
title: a final RETURN paged by SKIP or LIMIT streams as a window over its batches
REFERENCES:
  - "[[adr/0555-operators-stream-rows-never-accumulate]]"
  - "[[adr/0682-engine-batch-consumer]]"
  - "[[adr/1044-connection-row-cap]]"
---

# 1047: A final RETURN paged by SKIP or LIMIT streams as a window over its batches

## Context

[ADR-0682](./0682-engine-batch-consumer.md) decision 4 streams a single-part
statement whose terminal `RETURN` maps each row, and the executor's
`streamable_part` excludes every `RETURN` that carries `SKIP` or `LIMIT`. Such a
statement lands its whole answer in a `Vec<Row>`, and the HTTP surface frames
that answer after the fact. A client that pages a large result with
`RETURN … LIMIT n` therefore holds the entire page in memory — measured on a
release `relate serve` over a 400k-relationship graph, eight concurrent clients
each running `MATCH (a)-[r]->(b) RETURN a.id, b.id, r.w LIMIT 400000` peaked at
about 1.8 GiB of resident memory, against about 0.7 GiB for the same statement
without `LIMIT` (the streamed form). `LIMIT` is the common way a client bounds a
result, so the shape that most needs a bound on memory is the one that opted out
of streaming.

A `RETURN` with `SKIP`/`LIMIT` and none of `DISTINCT`, `ORDER BY`, grouping or an
aggregate still projects each row independently. The page only decides which
rows pass and when the pull ends, so it needs a counter, not retention
([ADR-0555](./0555-operators-stream-rows-never-accumulate.md)).

## Decision

1. **A paged map-each-row terminal streams.** `streamable_part` admits a final
   `RETURN` whose projection maps each row and whose `SKIP`/`LIMIT` bounds are
   row-invariant (`page_bounds_are_row_invariant`). One predicate,
   `streams_terminal`, states the rule; `maps_each_row` (the `WITH` rule) is that
   predicate with no page. A bound that differs per evaluation, such as one
   built on `rand()`, keeps the materialized terminal, which resolves it once
   over the projection.
2. **The page is a window across the batches, resolved once.** The terminal
   resolves the clause's bounds once with the one page spelling
   (`resolve_page_bounds`, so a bound's type and range errors are the
   materialized path's own) and projects each batch with the clause's `SKIP` and
   `LIMIT` removed, so no batch pages itself. A window then drops the first
   `skip` rows as they pass, keeps at most `limit`, and once the limit is met
   stops the input stream (`RowStream::stop`) and ends the statement
   successfully. `LIMIT 0` pulls nothing and still announces the columns.
3. **Nothing else changes.** Breakers (`DISTINCT`, `ORDER BY`, aggregation),
   `UNION`, `USE`, writes and `PROFILE` keep their ADR-0682 forms; ordered
   windows keep the top-k container ([ADR-0555](./0555-operators-stream-rows-never-accumulate.md)).
   The answer, its columns, its order and its summary are what `query` returns.
   The engine row cap ([ADR-1044](./1044-connection-row-cap.md)) applies to the
   rows the window passes.

This is a general path, not a specialisation: it shortcuts nothing for one data
shape, and the materialized path it replaces for this class stays the answer for
every shape above.

## Consequences

- A paged answer holds one batch, like an unpaged one: peak memory does not
  grow with the page size. A test pages two million generated rows to 1.9
  million under a pool that cannot hold them.
- A test compares the streamed and collected answers at the page edges: inside a
  batch, on a batch boundary, past the end, a zero limit, skip-only and
  limit-only pages, and a `RETURN *`.
- The HTTP surface streams a `LIMIT`-bounded answer once it passes its framing
  threshold, with no change to the wire.
- ADR-0682's open follow-ups are unchanged: `PROFILE`, writes and the breaker
  forms.
