---
type: adr
area: engine
claim: 76818f0a86d3a096aa0a2a8988c106de0caa8e4a
date: 2026-12-20
deciders: Relate maintainers
name: 0952-wasm-clone-bundle-to-memory
status: accepted
tags:
  - storage
  - wasm
title: "A writable in-memory clone of .rl bundle bytes on wasm — the clone grammar with a MemoryVfs destination, one synchronous surface spelling"
REFERENCES:
  - "[[adr/0042-graph-memory-limit]]"
  - "[[adr/0074-single-file-bundle-vfs]]"
  - "[[adr/0085-wasm32-build-split]]"
  - "[[adr/0105-optional-parquet-codec]]"
  - "[[adr/0136-read-only-open]]"
  - "[[adr/0145-wasm-opfs-vfs]]"
  - "[[adr/0161-exclusive-destination-creation]]"
  - "[[adr/0500-store-target-and-load-source]]"
  - "[[adr/0835-open-and-clone-from-bundle-bytes]]"
  - "[[adr/0836-wasm-bundle-bytes]]"
  - "[[adr/0935-export-bundle-bytes]]"
  - "[[adr/0982-wasm-host-stack-budget]]"
---

# ADR-0952: A writable in-memory clone of .rl bundle bytes on wasm — the clone grammar with a MemoryVfs destination, one synchronous surface spelling

## Context

A wasm page can hold a `.rl` bundle's bytes in two ways today
([ADR-0836](./0836-wasm-bundle-bytes.md)): `RelateDb.openBundle(bytes)`, a
read-only ephemeral view, and `await RelateDb.cloneBundle(bytes, "opfs://name")`,
a writable store on the origin-private file system. A host that wants a
prebuilt graph as the *start* of a short-lived, writable, in-memory database
has neither. `openBundle` refuses writes
([ADR-0500](./0500-store-target-and-load-source.md) §4: an ephemeral load has
nothing to write back to), and `cloneBundle` needs OPFS: a dedicated worker, a
fresh name per store, 65 sync access handles per store, and an origin that
grants OPFS at all. The only writable in-memory route is to read every row out
of a view and replay it into `new RelateDb()`, which loses the bundle's
constraints and indexes until the page creates them again.

[ADR-0835](./0835-open-and-clone-from-bundle-bytes.md) already decided how a
writable store comes from a bundle: only through the **clone grammar**, never
by writing in place on the caller's bytes. [ADR-0836](./0836-wasm-bundle-bytes.md)
made the clone's destination a caller-supplied `Vfs`
(`Database::clone_from_bytes_into_vfs`), and [ADR-0935](./0935-export-bundle-bytes.md)
added an in-memory destination for export. The engine therefore already has
everything a writable in-memory clone needs; what is missing is the wasm
surface and its contract.

## Decision

1. **The clone grammar with a `MemoryVfs` destination; no new engine mode.**
   The wasm backing `OpenBacking::CloneBundleMemory` creates an empty
   `MemoryVfs` and calls `Database::clone_from_bytes_into_vfs` exactly as the
   OPFS clone does. No `OpenMode` variant is added: a third mode beside
   `ReadOnly` and `Ephemeral` would re-open [ADR-0500](./0500-store-target-and-load-source.md)'s
   rejection of mode flags, while the clone grammar already keeps "a writable
   store comes only from a clone" true. The source bytes are only read.
2. **One synchronous surface spelling.**
   `RelateDb.cloneBundleToMemory(bytes, preview?, options?)` returns a handle
   directly, not a promise: there is no OPFS pool to prepare and no worker to
   cross, so a game loop or a page thread can call it. `cloneBundle` keeps its
   OPFS meaning and its promise; it does not grow a `":memory:"` destination,
   which would be the one `cloneBundle` form that is synchronous in substance
   and asynchronous in type.
3. **The handle behaves as `new RelateDb()`.** Writes, explicit transactions,
   `setStatementTimeout`, `setCancelSignal`, per-call options and
   `exportBundle` work; `preview` and `options` are the constructor's and ride
   the handle. The bundle's constraints and indexes are live: a uniqueness
   constraint the bundle carries refuses a duplicate on the writable handle.
   `reset()` leaves an empty in-memory store, as for `new RelateDb()` — it does
   not reload the bundle. Nothing durable is created and `free()` releases
   everything. Like every constructor it refuses on a dead instance — one that
   trapped or panicked — with the typed engine-poisoned error
   ([ADR-0982](./0982-wasm-host-stack-budget.md)), never opening a store on it.
4. **Isolation.** Any number of handles can be cloned from one buffer; each
   has its own state, a write on one is invisible to the others, and the
   buffer is never written.
5. **The input rules are `openBundle`'s.** The same validation runs before
   anything is created (container, catalog and embedded WAL), a wasm32 build
   decodes a JSON or Markdown checkpoint (or none yet), and a Parquet
   checkpoint refuses with the same codec-unavailable error
   ([ADR-0105](./0105-optional-parquet-codec.md), [ADR-0085](./0085-wasm32-build-split.md)).
   Bytes that are not a bundle refuse with the same message `openBundle`
   gives.
6. **The loaded graph counts toward `logicalGraphSizeLimit`.** The load itself
   is not refused — the same as `openBundle`, which does not apply the limit
   to a load — and the handle serves reads. But the loaded graph is the
   handle's live graph, so a write that would take it past the limit is
   refused with the typed `capacity exceeded` error, exactly as for a handle
   that built the same graph with statements
   ([ADR-0042](./0042-graph-memory-limit.md)).
7. **Additive; nothing existing changes.** `openBundle`, `cloneBundle` and
   `exportBundle` keep their contracts, error text and defaults. This adds one
   export and no breaking change to any public surface.

## Alternatives considered

- **A third `OpenMode` variant ("writable ephemeral").** Load, release the
  source, then accept writes as `:memory:` does. Rejected: the clone grammar
  already expresses it without a mode, and ADR-0835 and ADR-0500 both
  decline a new mode for what a destination expresses.
- **`cloneBundle(bytes, ":memory:")`.** Reads naturally beside the OPFS form,
  but the function is `async` because it prepares an OPFS pool, so the
  in-memory form would still return a promise and could not be called from a
  synchronous game loop. A separate synchronous export is clearer.
- **Writable in place on the caller's bytes.** Rejected in ADR-0835 and not
  revisited: it would mutate the caller's buffer or silently copy it.
- **Do nothing; replay rows into `new RelateDb()`.** Loses the bundle's
  schema and is slower than not using a bundle.

## Consequences

- A host can ship a prebuilt, validated persona graph and start any number of
  independent writable in-memory copies, with the schema intact, on the page
  thread with no worker and no OPFS.
- Cost, measured on the release bundle (a bundle of 2,074 nodes and 700
  relationships with 2 uniqueness constraints and 4 range indexes; median of
  25 runs after warm-up, Node): one handle opens in 14 ms against 9 ms for the
  read-only view and 20 ms seeded by batched statements; eight handles take
  114 ms against 51 ms and 156 ms. The clone costs more than the view because
  it is a full writable open: the bytes are loaded, a checkpoint image is
  published into the `MemoryVfs`, and that image is opened writable, so the
  graph is loaded twice. A single-load path is a possible later change and
  does not alter this contract.
- Linear memory per handle is the loaded graph plus the checkpoint image and
  log the `MemoryVfs` holds; eight cold handles grew linear memory by about
  12 MB against 9 MB for eight views.
- A host that imports files from other users still validates their size and
  structure before handing bytes to the engine.
