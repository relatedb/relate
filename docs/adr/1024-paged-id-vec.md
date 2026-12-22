---
type: adr
area: engine
claim: 920e3c3a2a51ac8625c38896549598733171ae76
date: 2026-12-22
deciders: Relate maintainers
name: 1024-paged-id-vec
status: accepted
tags:
  - perf
  - storage
title: Paged id-indexed slot stores that free empty blocks
REFERENCES:
  - "[[adr/0202-graph-floor-memory]]"
  - "[[adr/0532-dense-id-stores]]"
  - "[[adr/0617-dense-slot-reservation-ladder]]"
  - "[[adr/1013-commit-time-version-reclaim-and-id-reuse]]"
---

# ADR-1024: Paged id-indexed slot stores that free empty blocks

## Context

[ADR-0532](./0532-dense-id-stores.md) replaced the four core entity and
adjacency hash maps (`nodes`, `rels`, `out_adj`, `in_adj`) with flat vectors
indexed by ID (`IdVec<T>`), reserved on the 1.5x growth ladder
([ADR-0617](./0617-dense-slot-reservation-ladder.md)).
[ADR-1013](./1013-commit-time-version-reclaim-and-id-reuse.md) added
commit-time ID reuse for IDs minted after the last published snapshot, which
bounds in-memory and within-checkpoint churn.

However, a long-running durable store with a rolling window of entities — for
example an append-only event journal that periodically checkpoints, archives
older events, and deletes their nodes — still grows its `IdVec` memory with
total IDs ever issued rather than with live entities:

1. **Post-checkpoint deletes cannot reuse IDs:** every published checkpoint
   raises `checkpoint_*_floor` so pre-snapshot IDs are not aliased in sidecar
   manifests, so monotonic IDs advance indefinitely.
2. **Flat vectors never free interior holes:** deleting 1,000,000 older
   contiguous nodes while keeping 8,000 recent ones leaves a 1.57M-slot
   (~120 MiB) flat array resident until `DENSE_SPAN_CAP_BYTES` (1 GiB).
3. **Reopen re-allocates the full span:** reopening a sparse on-disk store
   whose live IDs sit around 1,100,000 immediately allocates a 120 MiB flat
   vector again.

## Decision

Replace the flat `dense: Vec<Option<T>>` inside `IdVec<T>` with a two-level
paged slot array:

1. **Fixed-size pages (`PAGE_SIZE = 1024`, `PAGE_SHIFT = 10`).**
   - `Store<T>` holds a directory `pages: Vec<Page<T>>` indexed by
     `idx >> PAGE_SHIFT`, where each `Page<T>` holds `slots: Vec<Option<T>>`
     (up to `PAGE_SIZE` entries, grown on the `dense_reserved` ladder so small
     graphs keep exact ladder sizing and full pages carry zero slack) and
     `live: u16` (count of occupied slots).
   - Lookups compute `pages.get(idx >> 10)?.slots.get(idx & 1023)?.as_ref()` —
     no `Box` indirection and no hashing, with the compact directory resident
     in L1/L2 cache.
   - Scans (`for_each`, `for_each_dense`, `fill_chunk_in_range_dir`) skip empty
     pages (`page.live == 0`) in O(1) instead of scanning deleted holes.

2. **Immediate reclamation of empty pages.**
   - Removing the last occupied slot in a page (`live` drops to `0`) drops
     `page.slots = Vec::new()` immediately, returning the page's slot buffer to
     the allocator and reducing `array_bytes()` by the freed page's reservation.
   - Both live rolling-window deletes (after unpinned commit-time reclaim or
     checkpoint GC) and reopening a sparse on-disk store allocate slot memory
     only for pages that hold at least one live entity.
   - IDs remain monotonic and unique; empty-page reclamation does not depend on
     ID reuse.

3. **Bounded directory cap with side-map fallback.**
   - The page directory is capped at `MAX_DIR_PAGES = 65_536` (`67,108,864`
     IDs, at most 2 MiB directory per store). Any ID at or above `MAX_PAGED_IDS`
     (or negative, or whose allocation fails) falls back to the existing
     `overflow: HashMap<i64, T>` side map, preserving ADR-0086's protection
     against a single wide ID reserving gigabytes.

4. **O(1) maintained memory accounting and exact admission estimates.**
   - `Store<T>` maintains `page_slot_bytes: u64` incrementally on every page
     growth and page drop, so `IdVec::array_bytes()` stays O(1):
     `dense_span_bytes(pages.len(), size_of::<Page<T>>()) + page_slot_bytes + overflow_bytes`.
   - `Graph::reclaim_node_chain` and `Graph::reclaim_rel_chain` charge the
     exact `array_bytes` delta when removing an emptied chain drops a page,
     preserving `used_bytes() == accounted_bytes()` ([ADR-0202](./0202-graph-floor-memory.md)).
   - Admission estimation (`estimate_redo_delta` / `DenseSpans`) uses the same
     paged placement policy (`PagedPlacement`), tracking `(dir_len, tail_len)`
     in `DenseSpans` and per-batch page lengths for interior pages so the
     estimate matches the applied charge to the byte.

## Alternatives considered

- **Reopen into the side map when `live << span`.** Fixes reopen only; a
  long-running process that never restarts still grows to 1 GiB. Rejected.
- **Re-number IDs during checkpoint compaction.** Breaks external ID stability
  and sidecar key manifests. Rejected.
- **Eagerly allocate full 1,024-slot pages on first insert.** Inflates tiny
  graphs (e.g., a 32-node graph with a 5 KiB logical memory cap would charge
  80 KiB for page 0). Growing each page's `Vec` on the `dense_reserved` ladder
  up to `PAGE_SIZE` avoids small-graph overhead while achieving 0% slack on
  full pages.

## Consequences

- Rolling-window workloads (e.g., ~8,000 live nodes after 1.1M issued IDs) drop
  from ~120 MiB to ~675 KiB in `IdVec` memory, both live and after reopen.
- Dense graphs also save memory: full 1,024-slot pages have zero ladder slack
  (only the single partial tail page carries ladder slack).
- The directory retains 32 bytes per 1,024 issued IDs (~0.031 B/ID, capped at
  2 MiB), which is negligible relative to live entity storage.
- `SpanTable` (the sealed adjacency arena's 6-byte span array) keeps its flat
  layout for now; only `IdVec<T>` is paged here.
