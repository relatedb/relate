---
type: adr
area: surface
claim: 3d0da6e910d707b3641e54029c7046e35408a1e4
date: 2027-01-02
deciders: Relate maintainers
name: 1091-the-wire-message-cap-is-a-row-of-the-limits-table
status: accepted
tags:
  - bolt
  - limits
  - docs
title: The 16 MiB wire message cap is a published row of the limits table
REFERENCES:
  - "[[adr/0514-ffi-param-caps-and-result-bound]]"
  - "[[adr/0996-one-limits-table-is-the-single-source-of-every-implementation-limit]]"
  - "[[adr/1039-bolt-nesting-follows-the-engine-cap-and-oversize-refusals-answer-a-failure]]"
---

# 1091: The 16 MiB wire message cap is a published row of the limits table

## Context

Bolt's chunked framing caps one message at 16 MiB across all its chunks, and the
C ABI params builder caps one string value at the same number. The value lived
as `MAX_WIRE_MESSAGE_BYTES` in `relate-core`, outside the limits table
([ADR-0996](./0996-one-limits-table-is-the-single-source-of-every-implementation-limit.md)).
The generated `docs/reference/limits.md` therefore listed the 32 MiB oversize
drain that the cap triggers, but not the cap. A client batching embeddings had
no page that stated the number.

## Decision

1. The cap is the constant `WIRE_MESSAGE_BYTES` and the published row
   `bolt-message-bytes` in `relate-model/src/limits.rs`: 16 MiB, fixed, no knob,
   refusal `42000` at runtime (the status a `Bolt message too large` FAILURE
   carries on Bolt 6.0).
2. `BOLT_OVERSIZE_DRAIN_BYTES` is derived as twice `WIRE_MESSAGE_BYTES`, so the
   two cannot drift.
3. `relate_core::MAX_WIRE_MESSAGE_BYTES` keeps its name and value and aliases the
   table constant. Bolt framing and the C ABI cap do not change.
4. The Bolt spec and compatibility matrix link the row; the compatibility matrix
   gains a "Message size" section with a worked batch size.
5. A `relate-bolt` test fails if the row differs from the cap the framer enforces
   or from the status the FAILURE carries.

## Consequences

- **BREAKING (public API, owner-approved):** `LimitId` gains the variant
  `BoltMessageBytes`. Code that matches `LimitId` exhaustively stops compiling
  until it handles the new row. The `api-break-approved` label is applied by a
  maintainer after the last push.
- No limit changes value and no wire behaviour changes.
