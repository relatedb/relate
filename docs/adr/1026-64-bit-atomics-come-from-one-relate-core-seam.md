---
type: adr
area: engine
claim: d7de85975d71ba54a00369dcbc07a0bfd0ad68c3
date: 2026-12-23
deciders: the maintainers
name: 1026-64-bit-atomics-come-from-one-relate-core-seam
status: accepted
tags:
  - workspace
  - portability
title: 64-bit atomics come from one relate-core seam, backed by portable-atomic where the target has none
REFERENCES:
  - "[[adr/0103-engine-surfaces-testing-layout]]"
---

# ADR-1026: 64-bit atomics come from one relate-core seam

## Context

The engine uses `AtomicU64` and `AtomicI64` for counters, timestamps,
generations and memory accounting, in about thirty source files across
`relate-core`, `relate-engine-api`, `relate-ir`, `relate-storage`,
`relate-executor` and `relate`. Every target built so far has native 64-bit
atomics, including wasm32.

Some std-capable targets do not. Their maximum atomic width is 32 bits and
`std::sync::atomic::AtomicU64` does not exist there: the ESP32 family
(`xtensa-esp32-espidf`, `riscv32imc-esp-espidf`) and other 32-bit targets
without a double-word atomic. A build for one fails at the first import.

`portable-atomic` provides the same types through a lock-based fallback and is
already in the workspace's dependency graph. It names the update method
`fetch_update`, while std renamed it `try_update` and deprecates the old name
(the engine builds with warnings denied, so the old name is not usable on the
native toolchain).

## Decision

1. **One seam, `relate_core::atomic64`.** Engine code takes `AtomicU64` and
   `AtomicI64` from it and never imports them from `std::sync::atomic`.
2. **Where the target has 64-bit atomics the seam re-exports std's types.**
   Native and wasm32 builds compile to what they did before: the types are the
   same types.
3. **Where it does not, the seam provides a thin wrapper over
   `portable-atomic`.** It dereferences to the fallback types and adds
   std's `try_update`, so call sites are identical on every target. The
   wrapper is compiled only on those targets.
4. **`portable-atomic` becomes a direct dependency of `relate-core`, for
   targets without 64-bit atomics only.** It is a small pure-Rust crate already
   in the lockfile; it is not a heavy dependency in the sense of rule R6 of
   [ADR-0103](./0103-engine-surfaces-testing-layout.md).
5. **The seam is for the engine crates (`relate/*`).** Surfaces, tools and
   test-support crates are host code that never builds for such a target and
   keep std's types.

## Alternatives considered

- **Narrow the counters to 32 bits.** Rejected: timestamps, generations and
  byte accounting would wrap, changing behaviour by target.
- **A `Mutex<u64>` stand-in written in the engine.** Rejected: it
  re-implements what `portable-atomic` already provides and tests.
- **A `cfg` at each use site.** Rejected: it spreads one target fact over
  thirty files.
- **Rename the five `try_update` calls to `fetch_update` and re-export the
  fallback types directly.** Rejected: std deprecates `fetch_update`, so the
  native build would warn on every call.
- **A clippy `disallowed-types` rule to keep new code on the seam.**
  Rejected: on native targets the seam re-exports std's type, and clippy
  resolves a re-export to its original path, so the rule flags the seam's own
  users too. A target compile check and a source-scan guard are the
  enforcement instead (follow-up).

## Consequences

- Native and wasm32 builds are unchanged.
- On a 32-bit-atomics target, 64-bit atomic operations take a short lock; the
  engine's hot paths there are slower than native, which is acceptable for a
  microcontroller.
- A new direct use of `std::sync::atomic::AtomicU64` in engine code compiles
  on native and breaks the 32-bit-atomics build. Until a guard exists, review
  and the target compile check catch it.
