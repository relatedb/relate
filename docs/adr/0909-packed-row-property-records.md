---
type: adr
area: engine
claim: abc12624876f685df514d78a5ddb83aab21a3820
date: 2026-12-12
deciders: the maintainers
name: 0909-packed-row-property-records
status: proposed
tags:
  - memory
  - storage
  - values
title: Packed per-node property records decoded on read replace the Vec<Value> property map
REFERENCES:
  - "[[adr/0033-compact-live-records-typed-csr]]"
  - "[[adr/0042-graph-memory-limit]]"
  - "[[adr/0665-vortex-columnar-property-store]]"
  - "[[adr/0864-checkpoint-promotion-from-global-key-counts]]"
---

# 0909: Packed per-node property records decoded on read replace the Vec<Value> property map

## Context

The live store holds each node's properties as two parallel power-of-two vectors
— interned key ids and `Value` slots ([ADR-0033](./0033-compact-live-records-
typed-csr.md)) — plus one heap allocation per string. On the 5.4M-node
StackOverflow store (47.9M properties, 8.8 per node: ~54% integers, ~25%
canonical datetime strings, ~21% other strings) this costs 863 B/node: a u32
pays the 48 B slot, and the 598 MB of string content costs ~2x itself in per-
string allocation overhead. The in-flight change boxing the two widest `Value`
variants (48 B to 32 B) shrinks the slot, not the shape. Checkpoint column
promotion ([ADR-0864](./0864-checkpoint-promotion-from-global-key-counts.md)) is
a file-format decision only — the restored live store materializes every
property into the same vectors — and the columnar experiment
([ADR-0665](./0665-vortex-columnar-property-store.md)) covers at most the
promoted base tier: the residual tail (28% of this store's properties), rows
written since the checkpoint, and deployments with the experiment off stay row-
store properties at full slot cost.

Prior art (survey in the design record): Neo4j's 41 B property record packs four
8 B blocks of 24-bit key id + 4-bit type + 36-bit inline payload, spilling long
values to 128 B dynamic-store blocks; SQLite grades integers 1/2/3/4/6/8 B
behind a serial-type byte; Umbra, DuckDB and Kuzu converged on the 16 B German-
string handle (12 B inline); JavaScriptCore NaN-boxes a value into 8 B;
LiveGraph keeps an untyped per-vertex property blob in copy-on-write blocks.

## Decision (proposed)

1. **One exact-size packed byte record per node version** replaces the
   two vectors: a count, then per property one key-and-tag varint byte (interned
   key id, type tag in low bits) and a width-graded payload — zigzag varint
   integers, fixed 8 B floats, tag-only booleans, inline len-prefixed string bytes,
   nested packed blobs for lists and maps. Absent keys cost nothing; the record is
   one allocation and `LiveNode` carries pointer plus length.
2. **Canonical datetime-shaped strings store as an 8 B civil pack, not
   a type change.** A string exactly matching `YYYY-MM-DD[ T]HH:MM:SS` stores as
   packed civil fields and decodes byte-identically — the value stays
   `Value::String`. Here 12.2M 19-byte date strings (239 MB content) become 8 B
   payloads. Promoting a date-string column to typed temporal moves the value's
   type, so it is the columnar tier's lever (an open win in
   [ADR-0665](./0665-vortex-columnar-property-store.md)), not this record's.
3. **Reads decode.** The `PropStore::point` / `point_batch` seam
   already returns owned `Option<Value>`, so the graph boundary is unchanged. The
   ~20 internal sites borrowing `&Value` today (index postings, predicate re-
   checks, overlay reads, constraint keys) switch to a borrowed decoded view —
   scalars by value, strings as `&str` into the record — so predicate paths never
   allocate; projection and materialization decode to owned `Value` as today.
4. **No format change; MVCC and update shape unchanged.** WAL redo ops
   and the checkpoint codecs carry `Value` already; encode and decode happen at the
   live-record boundary behind the existing `from_map` / `to_map` /
   `tagged_json_len` signatures, so nothing on disk moves and migration is a
   restart. Versions stay copy-on-write; a SET decodes, edits and re-encodes one
   ~180 B record (decode measured at ~135 ns; encode is the symmetric walk), and the
   charge walk ([ADR-0042](./0042-graph-memory-limit.md)) charges live bytes.
5. **Measured shape** (per-option bytes/node in Alternatives): ~175
   B/node vs 863 today, a 4.9x cut; the datetime pack is ~25 B/node of it. A point
   read scans one record (~40 ns vs ~9 ns for a slot probe, cache-miss dominated),
   a full decode ~134 ns/node vs ~19 ns — noise beside the morsel batch paths,
   which decode one value per node through the same seam. No SIMD kernel is
   warranted at an ~80 B record; batch-SIMD decode belongs to the columnar tier.

## Alternatives considered

Bytes/node on the 5.4M-node store, measured or computed from its property census
(25.7M ints, 12.2M datetime strings, 10.0M other strings, 598 MB string content):

| Option | B/node |
| --- | --- |
| Today (48 B slot) | 863 (measured census) |
| 32 B slot (in-flight) | ~600 |
| 16 B typed slot + German string | ~310 |
| 8 B NaN-tagged word | ~220 |
| Neo4j record (41 B, 4x8 B blocks) | ~330 |
| Per-label typed columns | ~165 |
| Strings only (German handles, 32 B slot) | ~660 |
| **Packed record (this ADR)** | **~175** (~165 with the low-cardinality dictionary) |

- **Neo4j's fixed-block record as-is.** The 8 B block makes a u32 cost
  8 B — the right instinct — but 36-bit inline payloads waste 5-6 B on the small
  ints that dominate this store, its short-string alphabet encodings fit nothing
  here (titles, tags and bodies exceed the block; displayNames and tag names are
  already free under a 12 B inline region), and its dynamic store would park every
  19 B date string in a 128 B block. The modern variant — varint-graded payloads,
  the byte-exact civil pack, content-exact strings in one exact-size record —
  halves its bytes. Kept as the baseline; not copied.
- **Alphabet-restricted short-string packing (Neo4j's numerical, alpha
  and alphanumeric encodings).** Measured on this store's strings: all 12.2M date
  strings match the canonical datetime shape, where the 8 B civil pack beats any
  alphabet encoding; the low-cardinality key (`contentLicense`, 3 distinct values)
  wants a dictionary id, not an alphabet; free text (title median 48 B, body
  median 169 B) exceeds every inline region; and the populations an alphabet could
  reach (displayName 86%, TagName 62% within 12 B) are already inline-free under a
  German-style cutoff. Rejected: no.
- **Per-label typed columns in the row store.** Matches the packed
  record's bytes and wins batch decode, but versions a shared columnar array under
  copy-on-write, pays a column rewrite per point SET, and duplicates the columnar
  experiment's tier — if that experiment graduates, the base tier leaves the row
  store anyway and the packed record remains the overlay and residual format.
  Rejected as the row-store shape; it is the columnar tier's shape.
- **8 B NaN-tagged words, or strings-only German handles in a 32 B slot.**
  The word spills f64 and wide integers to pointers and caps inline strings at
  5-6 B; the handles-only variant leaves ~460 B/node of slot cost untouched.
  Both rejected as endpoints; the handle shape survives as the borrowed string
  view.
- **Value interning / a global string dictionary.** A refcounted pool
  under MVCC adds an atomic update per string write and an epoch reclamation
  problem; none of Umbra, DuckDB, Kuzu or HyPer chose it for the hot row store.
  Rejected until a measured dedup ratio justifies it; the per-key low-cardinality
  dictionary is the bounded version and a later, separately measured slice.

## Consequences

- Slices, each with before/after census, RSS and query-latency
  evidence: (1) the packed record behind the existing `CompactProps` API with the
  borrowed read view (~863 to ~200 B/node); (2) the datetime civil pack (~200 to
  ~175); (3) the per-key low-cardinality dictionary, only if its win survives
  slice 2 (~175 to ~165 here). Exact-fit property vectors are subsumed by slice 1.
- The `PropStore` seam and the borrowed view are the read-API decision:
  no caller outside the store module sees the packed form, and the columnar
  experiment's adapter implements the same seam. If that store graduates, promoted
  base-tier properties leave the row store and this record serves the residual
  tail and the write overlay; the two changes are independent and land in either
  order.
- Read cost moves ~30 ns onto point reads and ~115 ns onto full-row decodes;
  projection-heavy full scans pay it, index-served and morsel-batch paths do not
  measurably. The perturbation invariant applies: inline vs clause predicates,
  parameters vs literals and reversed directions keep their current plans and
  latencies. The 32 B `Value` slot change stays valuable for transient query
  values; this ADR supersedes it only as the stored-property representation.
