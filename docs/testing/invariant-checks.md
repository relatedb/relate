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
is exempt). The weekly test lane that uses them comes in a later slice.

## The release witness

A build with both cfgs embeds a fixed 32-byte marker
(`RELATE-UNCHECKED-INVARIANTS-v1` and two NUL bytes, the `WITNESS` static in
`invariant.rs`), and a default build never does: the static is compiled only
under the switch. `#[used]` alone does not keep a static in a linked
binary, so under the switch `invariant::witness()` reads it through
`black_box` and the off branch of every switched site calls `witness()`;
any artifact that contains a switched site therefore contains the marker.
The default `witness()` is empty, so default codegen is unchanged.

Releases are proven free of the cfg by looking for those bytes:

- `cargo xtask check-invariants --artifact FILE...` fails when a named file
  carries the marker and errors on a missing or unreadable one. It searches
  bytes, so a wheel or `.tgz` is unpacked first: `scripts/witness_scan.sh DIR [GROUP...]`
  does that, fails when a required artifact group is absent or the
  directory is empty, and is the body of the `witness-scan` composite action. The release workflow's
  `artifact-witness` job runs it over the CLI binaries, the FFI libraries,
  the wheels, the wasm package and the npm packages, and gates the tag; the
  heavy dry-run tier runs the same composite over the extension the sdist
  install builds.
- `scripts/check-package.sh` refuses (exit 1, naming the variable) when
  `RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`, `CARGO_BUILD_RUSTFLAGS` or a
  `CARGO_TARGET_<triple>_RUSTFLAGS` names the cfg, and in `--verify` mode
  (the heavy dry-run tier's crates-closure leg) byte-scans the
  `relate-core` rlib cargo built from its archive; an absent rlib is an
  error. `scripts/tests/test_check_package_env.sh` covers the refusal.
- `cargo xtask check-package` applies the same refusal and scans the
  extracted `relate-core` rlib through the same scanner. No CI lane runs
  that command today, so it is covered by unit tests only.

The tests compile `invariant.rs` directly with `rustc` (no workspace
build): the default build carries no marker and passes the scan, a build
with both cfgs carries it and fails the scan, the switch alone fails to
compile.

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

`--artifact FILE...` replaces the tree check with the release witness
search above (exit 1 on a carrying file, 2 on an unreadable one).

## Adding a site

1. Confirm both classifications call it switchable (the rules above).
2. Replace the assertion with the matching macro, keeping the message
   verbatim; add the file to the allowed set only through the policy in
   `testing/xtask/src/invariants/mod.rs`.
3. Run `cargo xtask check-invariants` and the crate's tests.

Tests: the default behaviour is pinned in `invariant_tests.rs`; the xtask
compiles `invariant.rs` with `rustc` under no cfg, both cfgs and the switch
alone (`cargo test -p xtask`).

## Executor sites kept always-on

The executor's release-shipped assertions that stay plain `assert!` or
`assert_eq!`, each with the reason it was not switchable:

| Site | Reason |
| --- | --- |
| `overlay/redo_log.rs` `restore_cursor` | A rollback cursor past the log would silently keep applied ops: a wrong result when off; no covering proof. |
| `exec/clause_arms.rs` `exec_create`, `exec/bulk/run.rs` `collect_delete_targets` | A disagreeing pairing would silently truncate in a `zip`: a wrong result when off; no covering proof. |
| `graph/pair_postings.rs` `post` | A negative id would silently enter a persisted posting table: a wrong result when off; no covering proof. It is the table's one entry guard; `Slot::one`'s copy of the same check is redundant behind it and switchable. |
| `exec/chunk.rs` `NullBitmap::get`, `NullBitmap::set` | Index-bounds guards on a per-row read and write: off, an out-of-range row inside the last word reads or sets a silent wrong bit; no covering proof. |
| `exec/shortcut_common.rs` `grouped_row` | Silent wrong result when off; no covering proof. |
| `eval/bytecode.rs` batch-row bounds (four) | The messages say a value exceeds `BATCH_ROWS`: a cap, and caps never switch. |
| `ctx.rs` `at_clause_offset` | The message says the offset exceeds the part length: a cap word, so it stays a plain assertion. |
| `vector_popcount.rs`, `vector_similarity/widen.rs` | Beside `unsafe`; never switchable. |
| `graph/property_counts.rs` | Mutating conditions, split and protected (see the ADR follow-up). |
| `graph/vortex_store.rs` | The experimental Vortex store is excluded. |
| `const` assertions | A const context has no off form. |
