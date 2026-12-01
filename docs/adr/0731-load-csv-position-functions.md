---
type: adr
area: engine
claim: e613ee3bf03e2c5679f342c3ad0b2588cfb12bdf
name: 0731-load-csv-position-functions
status: proposed
tags:
  - cypher
  - load
title: LOAD CSV position functions linenumber() and file()
REFERENCES:
  - "[[adr/0081-opt-in-load-csv-file-capability]]"
  - "[[adr/0555-operators-stream-rows-never-accumulate]]"
---

# ADR-0731: LOAD CSV position functions linenumber() and file()

## Context

The function catalogue lists `linenumber()` and `file()` (the Cypher
`LOAD CSV` functions), but no evaluator backed them: a call failed as an
unknown function. Neo4j specifies both as zero-argument, `null` outside a
`LOAD CSV`, with `linenumber()` counting the header record as line 1 and
`file()` returning the absolute path of the source.

[ADR-0081](./0081-opt-in-load-csv-file-capability.md) confines local sources to a configured root and leaks no
host path in errors. The clause is a streaming generator
([ADR-0555](./0555-operators-stream-rows-never-accumulate.md)): it builds one row per record and never holds the records.

## Decision

- **Position travels on the row.** Each row `LOAD CSV` builds carries two
  hidden `__` columns, the record's 1-based number and the source. The
  functions are zero-argument form rows reading them; they are flagged
  non-deterministic so no row-stable shortcut hoists the call.
- **`linenumber()`** is the 1-based record number in the source. Under
  `WITH HEADERS` the header is line 1 and the first data row is 2; without
  headers the first row is 1. A blank record counts as a line; a quoted
  multi-line field is one record.
- **`file()` is the source as the query spelled it**, not the resolved
  path. [ADR-0081](./0081-opt-in-load-csv-file-capability.md)'s rule that no host path reaches a query author
  holds; the registry description changes from "absolute path" accordingly.
- Both are `null` outside a `LOAD CSV` and on a row a projection rebuilt.

## Consequences

- Neo4j answers from session state ("the most recent `LOAD CSV`"), so
  `WITH row RETURN linenumber()` returns a number there and `null` here;
  `WITH row, linenumber() AS n` agrees in both. The spec documents it.
- `file()` differs from Neo4j for local files (spelled source, not the
  absolute path). Remote sources are not supported by this clause.
- Rows carry two more columns, so the clause's per-row charge widens by two.

## Alternatives considered

- **Session-level "current LOAD CSV" state.** Matches Neo4j after a
  projection, but needs executor-global mutable state across the streaming
  pipeline and breaks under reordering and nested subqueries.
- **Canonical absolute path for `file()`.** Matches Neo4j and the old
  description, but exposes the host directory layout to query authors.
