---
type: adr
area: surface
claim: e5a54de33e29b877cc899865cc89a7b0086e303e
date: 2026-12-27
deciders: Relate maintainers
name: 1056-result-counters-and-notifications-join-the-cross-surface-parity-outcome
status: accepted
tags:
  - testing
  - surfaces
  - parity
title: Result counters and notifications join the cross-surface parity outcome
REFERENCES:
  - "[[adr/1054-one-scenario-set-runs-on-every-surface-and-is-compared-with-the-rust-api]]"
  - "[[adr/0216-javascript-client-ergonomics]]"
  - "[[adr/0309-bolt-summary-metadata-neo4j-4-4]]"
  - "[[adr/0363-query-notifications]]"
---

# ADR-1056: Result counters and notifications join the cross-surface parity outcome

## Context

[ADR-1054](./1054-one-scenario-set-runs-on-every-surface-and-is-compared-with-the-rust-api.md)
compares the column names, the rows, the resolved namespace, the query type
and the engine error code on every surface, and names result counters and
notifications as "a later extension, named as deferred until then". The
contract is that result metadata stays aligned across surfaces, and these two
pieces are result metadata: a surface can report a write as having created no
node, or drop the notification an `EXPLAIN` raises, with every suite green.

The surfaces carry them in different shapes. The C ABI and MCP return the
engine-native JSON (the 11 snake_case counters; a notification array with
`code`, `gql_status`, `severity`, `category`, `title`, `description`, `remedy`
and, on operator-scoped kinds, `operator_id`). HTTP returns a `counters` object
that is present only when the request asked for it or the statement updated the
graph, and a Neo4j-shaped `notifications` array that is absent entirely when
the list is empty.

## Options

1. **Compare the whole notification record.** The strictest form, but the
   surfaces render different subsets of it (HTTP omits `gql_status`, `remedy`
   and `operator_id` by design), so the gate would be red on documented
   differences or would need a per-surface projection per field.
2. **Compare counters and the ordered list of notification codes.** The code is
   the one key every surface carries, and it identifies the kind, which fixes
   severity, category and title.
3. **Keep them deferred.** Leaves a write that reports the wrong counters green
   on every surface.

## Decision

Option 2.

- **Counters** are the 11 mutation counters of the wire form (`nodes_created`,
  `nodes_deleted`, `relationships_created`, `relationships_deleted`,
  `properties_set`, `labels_added`, `labels_removed`, `indexes_added`,
  `indexes_removed`, `constraints_added`, `constraints_removed`), zeros
  included. A surface that returns fewer than the 11, a name outside them, or a
  value that is not a non-negative integer is refused by the reader, never
  padded. Every surface is compared on every counter.
- **Notifications** are normalized to the ordered list of their codes. The
  order is the engine's emission order and is compared as a list, so a reorder
  or a duplicate is a divergence. The reference comes from the Rust API like
  every other field.
- **HTTP asks for counters** (`includeCounters`), so that the surface's
  documented rule (counters present when requested or when the graph was
  updated) never makes a counter absent from the comparison.
- **HTTP omits an empty notifications list** by specification: the
  `notifications` entry of the response envelope in the HTTP API spec says the
  member is "absent entirely when the list is empty (a plain run carries
  none)". Only on HTTP, only when the reference list is empty, the HTTP runner
  reads an omitted member as the empty list, citing that sentence. An omitted
  member where the reference list is not empty stays a divergence, and a test
  holds that line: a non-empty list that HTTP drops is reported against the
  field, never normalized away. On every other surface a missing member is a
  divergence as before.
- **The comparison stays typed.** The divergence names the scenario, the surface
  and the field: one counter by name, or the notification list.
- **Scenarios** cover each counter family (nodes, relationships, properties,
  labels, index and constraint DDL, a write with no change) and statements that
  raise a notification and ones that raise none.

## Consequences

- A surface that reports a wrong counter, drops or reorders a notification, or
  stops returning either, fails the PR that changes it, naming the field.
- The notification record's other keys (severity, category, title, description,
  remedy) are covered by the one code that fixes the kind, and the surfaces'
  own tests keep the full records. A kind whose rendering differs under the same
  code is outside this gate.
- HTTP is the one surface with a reading rule for absence, and the rule is one
  sentence long, cited, and tested against the case it must not hide.
- No change to a public surface: the gate reads what the surfaces already
  return.
