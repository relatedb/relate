# Invariant checks

Internal and unsupported. This page is the only documentation of the
switchable invariant macros ([ADR-0983](../adr/0983-switchable-internal-invariant-checks.md));
they are `#[doc(hidden)]` in `relate-core` and not part of any public
surface.

## What they are

`invariant!`, `invariant_eq!`, `debug_invariant!` and `debug_invariant_eq!`
(in `relate_core::invariant`) replace `assert!`, `assert_eq!`,
`debug_assert!` and `debug_assert_eq!` at internal-invariant sites, where a
failure means an engine bug. A message is mandatory. In every shipped and
default build each expands to exactly the assertion it replaces: same
message, same panic location (the caller's line), same debug or release
presence. A debug-only site never enters a release build.

A research test build can switch them off with two rustc cfgs, never Cargo
features:

| cfg | Meaning |
| --- | --- |
| `relate_unchecked_invariants` | Switch the checks off. A site becomes a plain no-op; its condition is type-checked but never evaluated. Never `unreachable_unchecked`. |
| `relate_unchecked_invariants_acknowledged` | Required beside the switch; without it the build fails with a `compile_error!`. Test-only. |

The cfgs are read once, into `relate_core::invariant::CHECKS`. They are
declared in the workspace `unexpected_cfgs` check-cfg list. They never
appear in `.cargo/config.toml`, a build script, a release or publish
workflow or a Dockerfile; `check-invariants` fails any file outside the
invariant module, the root manifest and the xtask that names them (prose
is exempt). The weekly test lane that uses them, and the release-artifact
witness, come in later slices.

## What may switch

A site is switchable only when both independent classifications call it an
internal, pure, boolean invariant that reads no untrusted input and guards
no `unsafe`; anything unproven stays a plain `assert!`. Never switchable:
caps and budgets, checks that keep a cap correct, re-validation of
untrusted input, `unsafe` guards, conditions with side effects, and the
experimental Vortex store. Only boolean assertions have an off form;
`expect`, `unwrap` and `unreachable!` sites stay.

## `cargo xtask check-invariants`

Per-PR, in the lint stage. Violations print as `<file>:<line>: <reason>`:

1. Calls only in the allowed crates (`relate-core`, `relate-executor`,
   `relate-storage`, `relate-write-local`, the `relate` facade), and not in
   the denied modules: decoders and codecs, the VFS, the WAL, snapshot
   loading, the value-depth module, the token ledger, the Vortex store. A
   policy entry no file matches is stale and fails.
2. Never in a `const` context, nor in or around `unsafe` (an `unsafe` fn,
   an `unsafe` block in the fn, an impl or trait holding `unsafe`).
3. A side-effect-free condition: no assignment, `&mut`, macro other than
   `matches!`, or call of a mutating method (`remove`, `insert`, `push`,
   `pop`, `take`, `fetch_*`, `compare_exchange*`, ...). The closure type
   check also rejects `&mut` capture and moves. A false positive takes a
   `let` before the call, never an exception.
4. No cap word in the message: cap, budget, quota, limit, meter, charge,
   exceeds (whole words, any case). That check stays a plain assertion.
5. A call inside another macro's body cannot be scanned and fails.

`cargo xtask check-invariants --inventory` prints every production
assertion site (`<crate> <file>:<line> <macro> <release|debug> <fn>
<unsafe-nearby|->`), reading the module tree and skipping `cfg(test)`
items. It is classification input for a conversion slice, never a list and
never a failure.

## Adding a site

1. Confirm both classifications call it switchable (the rules above).
2. Replace the assertion with the matching macro, keeping the message
   verbatim; add the file to the allowed set only through the policy in
   `testing/xtask/src/invariants/mod.rs`.
3. Run `cargo xtask check-invariants` and the crate's tests.

Tests: the default behaviour is pinned in `invariant_tests.rs`; the xtask
compiles `invariant.rs` with `rustc` under no cfg, both cfgs and the switch
alone (`cargo test -p xtask`).
