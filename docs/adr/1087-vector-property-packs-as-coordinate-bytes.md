---
type: adr
area: engine
claim: 18283f7f030c9620925628eb19d9d47ffbfe1916
date: 2026-12-30
deciders: the maintainers
name: 1087-vector-property-packs-as-coordinate-bytes
status: accepted
tags:
  - perf
  - storage
  - values
title: A vector property is packed as its coordinate bytes in the node record
REFERENCES:
  - "[[adr/0706-vector-packed-coordinates]]"
  - "[[adr/0735-vector-compact-durable-encoding]]"
  - "[[adr/0909-packed-row-property-records]]"
---

# 1087: A vector property is packed as its coordinate bytes in the node record

## Context

[ADR-0909](./0909-packed-row-property-records.md) packs each node version's
properties into one byte record read through a borrowed view. It gave
temporal, point, uuid and vector values one spelling, a length-prefixed
tagged-JSON blob, on the premise that they are a small share of stored
properties. The premise holds for the record's size and fails for the read
path of a vector search.

A vector's tagged-JSON form is `{"t":"vector",...}` with the coordinates as
base64 text. Every read of a vector property out of a record (the exact
similarity sweep reads one per node, the binary companion's build and its
rerank read one per row) parsed that text with `serde_json`, base64-decoded
it, validated every coordinate through the decode checks, and then ran the
`Value::vector` constructor's second per-coordinate walk. Before ADR-0909 the
same read cloned an `Arc` onto the stored coordinates.

Measured on the same machine at 30 000 nodes of 1024 `FLOAT32` coordinates,
cosine, `LIMIT 10`, minimum of 21 runs per cell, three alternating rounds
against the commit before ADR-0909 (the load average was 40 to 90 throughout,
so only the ratios carry):

| Search | before ADR-0909 | after ADR-0909 | this decision |
| --- | --- | --- | --- |
| exact sweep (`quantization.type: NONE`) | 7.2 to 11.3 ms | 39 to 43 ms | 12 to 15 ms |
| binary companion | 0.8 to 1.3 ms | 4.0 to 4.5 ms | 0.8 to 1.2 ms |

## Decision

1. A `Value::Vector` is stored in the record under its own tag. The payload
   is a length-prefixed body of a kind code, a family code, the dimension as
   a varint, and the coordinates as the durable little-endian bytes
   ([ADR-0735](./0735-vector-compact-durable-encoding.md)). Kind and family
   codes are positions in one table each (`VectorCoordKind` listed once in
   the record module, `VectorFamily::ALL`), so no second vocabulary exists.
2. A read decodes the bytes straight into the shared coordinate buffer
   (`VectorCoords::from_trusted_le_bytes`, one allocation) and builds the
   value through `Value::vector_trusted`, which skips the per-coordinate walks
   that guard bytes from outside the process. A debug build still runs the
   check. The record is only ever written by `encode` from a conforming
   `Value::Vector`, which is the trust boundary; the WAL, checkpoint and wire
   decoders keep the validating `decode_durable_bytes`.
   The read still checks the structure it relies on: an unknown kind or
   family code, a truncated head, or a declared dimension that disagrees with
   the coordinate bytes is a typed internal error, never a wrong value. The
   trusted constructor is `#[doc(hidden)]` and reports through the invariant
   seam of ADR-0983.
3. Points, uuids and temporals keep ADR-0909's tagged-JSON spelling. The
   WAL, checkpoint and wire forms of a vector are unchanged, so no stored
   store, snapshot or client changes; only the in-memory record layout does.
4. The memory account changes with the record: a vector record is the raw
   coordinate bytes plus a few bytes of head, about three quarters of the
   tagged-JSON text it replaces.

## Consequences

- The exact sweep and the companion's build and rerank return to the
  pre-ADR-0909 cost class. The exact sweep still copies the coordinates per
  node, where the `Arc` clone did not, so it stays about 1.3 to 1.7 times the
  older figure; a borrowed scoring kernel over the record bytes would close
  that and is not part of this decision.
- Vector-bearing stores are smaller in memory. The memory ratchets only move
  down.
- A record is not self-describing JSON for vectors any more; the one decoder
  is `read_vector` beside the encoder, and the record tests round-trip every
  coordinate kind and family.

## Later references

Refines [ADR-0909](./0909-packed-row-property-records.md) decision on the
tagged-JSON blob for vector values.
