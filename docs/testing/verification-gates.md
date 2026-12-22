# Verification gates

The verification gates beyond the final gates in [`AGENTS.md`](../../AGENTS.md).
This is the one table of them: what each checks, where it runs, how to run
it before you open a PR, and what to do when it is red. A PR that adds or
changes a gate updates its row in the same change. CI lanes and their
triggers: [`pr-checks.md`](pr-checks.md).

Each row gives its measured CI time (where one was measured, on a recent
run of the `linux-4-core-x86` lanes; "not measured" means no run was timed
for this table) and the exact command to run it locally first, so a runner
is not spent on what a laptop answers in seconds.

Status is `live on main` or `pending #PR` (the open PR that lands it; the
row's command is then that PR's, and moves with it). The gates that are
live and runnable on one machine run together with `make verify-local`.

## The gates

Reaction codes: **fix** (change the code), **ratchet** (a shrink-only
allowlist or count; an entry can only be removed), **waiver** (an in-place
attribute with a reason), **label** (a maintainer other than the author
applies it), **escalate** (stop and ask the owner).

| Gate | Status | Checks | Runs | CI time | Local command | When red | ADR |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Code shape | live on main | No `.rs` file over 1000 lines, no `pub mod x` plus re-export of its items; the allowlist may only shrink | per-PR, lint stage (not path-filtered) | in Lint, 5.4 min for the stage | `cargo xtask shape --base origin/main` | fix (split the file, drop the re-export); ratchet: delete the entry you made obsolete, never add one | [0958](../adr/0958-code-shape-rules-are-an-xtask-gate.md) |
| Unsafe policy | live on main | Every crate without `unsafe` carries `#![forbid(unsafe_code)]` in every target root | per-PR, lint stage (not path-filtered) | in Lint (same stage) | `cargo xtask check-unsafe` | fix (remove the `unsafe`, or restore the forbid); a new `unsafe` in a forbidden crate removes its forbid in the same diff, which is a review decision, not a way past the gate | [0959](../adr/0959-unsafe-code-policy-gate.md) |
| Invariant checks | live on main (#2334) | `invariant!`-family calls stay inside the allowed crates, outside denied modules, in no `unsafe` or `const` context, with a side-effect-free condition, no cap word in the message, and the cfg names only in allowed files; `--artifact` proves built files free of the unchecked-invariants witness, and `scripts/check-package.sh` refuses a build that names the cfg and, with `--verify`, scans the built `relate-core` rlib. Known blind spot: the release workflow's static check that every required artifact group matches an `upload-artifact` name (`scripts/tests/test_witness_scan.sh`) cannot see the `cli` job's upload, which is named entirely by `${{ matrix.artifact }}` and so matches any text; the `relate-darwin-*` and `relate-windows-*` groups pass it because of that wildcard, not because a literal name matches, so a rename of those uploads would fail only at release time | per-PR, lint stage (not path-filtered); `--artifact` in the release workflow (an `artifact-witness` job gating the tag) and the heavy dry-run tier (the sdist install and the crates-closure `--verify` leg) | in Lint (same stage), seconds | `cargo xtask check-invariants` (`--inventory` lists assertion sites; `--artifact FILE...` scans built files) | fix (use a plain `assert!` for a protected check, split a side effect into a `let`); a stale policy entry is a review decision | [0983](../adr/0983-switchable-internal-invariant-checks.md) |
| Unchecked invariants lane | pending #2407 | The tests of `relate-core`, `relate-executor` and `relate` built with the switchable checks compiled out: the failing set equals `scripts/unchecked-invariants-expected-failures.txt` exactly (an unlisted failure, a listed test that passes, is skipped or is absent, a per-test timeout, or an empty run is red); the build really is unchecked (`check-invariants --artifact` exits 1 on its `relate-core` test binary, 0 on a default build's) | weekly (Sundays 02:20 UTC) and `workflow_dispatch`, never per PR, never a merge gate | weekly, off the merge path; budget 75 min (`timeout-minutes`); laptop, 10 cores: about 5 min cold build plus 5 min of tests; the CI runner is not yet timed | `bash scripts/unchecked-invariants-lane.sh` (the comparer alone: `make test-unchecked-invariants-scripts`) | fix: an unlisted failure is reliance on a check (restore the check, or prove it internal and say so in its ADR); a stale entry means its site changed, so remove the entry in that change; a timeout is a check acting as a loop bound. Never add an entry to make the lane pass | [0983](../adr/0983-switchable-internal-invariant-checks.md) |
| Gate changes | live on main (advisory) | `cargo xtask gate-change`: reports lines that weaken a gate: ratchet-list entries, removed CI commands, `needs:` edits, swallowed failures, `EXPECTED_FAILURES`, added `#[ignore]` / `#[allow]` / new `#[expect]`, lowered lint levels, `clippy.toml` edits, `-A` flags, `deny.toml` exceptions | per-PR, lint stage | in Lint (same stage), seconds | `cargo xtask gate-change --base origin/main` | never fails; read the job summary and justify each line in the PR | [0977](../adr/0977-gate-weakening-diff-report-is-advisory.md) |
| Crate boundaries | live on main | Dependency rules R1-R5, R7, R9 over the resolved workspace graph | per-PR, lint stage | in Lint (same stage) | `cargo xtask check-boundaries` | fix; escalate if the layout itself must change (needs an ADR) | [0103](../adr/0103-engine-surfaces-testing-layout.md) |
| ADR numbers | live on main | ADR mint proof, numbering, status of cited ADRs; no CIP references | per-PR | 1 min | `python3 scripts/check_adr_numbers.py --base origin/main` | fix | [0621](../adr/0621-adr-markdown-vault.md) |
| Invariant registry | live on main | Not a check: one table of named invariants, each with an id, a home and an evidence class. New checks name the id they serve | review | n/a (review) | [`docs/verification/invariants.md`](../verification/invariants.md) | fix (add the id to your test or gate) | [0964](../adr/0964-named-verification-invariants.md) |
| Workspace lints | live on main (#2235) | A `[workspace.lints.clippy]` table; sites a fix cannot reach carry `#[expect(lint, reason)]` in place | per-PR (clippy lint stage) | Lint 5.4 min, plus the next row | `cargo clippy --workspace --all-targets --exclude relate-python -- -D warnings` | fix first; waiver only with a specific reason and only where no fix exists; `#[expect]` that no longer fires is itself red, so remove it | 0963 |
| Lint (all features) | live on main (#2271) | Workspace clippy with every non-Vortex feature on, so feature-gated code is linted too | per-PR, ready PRs | one clippy build, not yet timed on a ready-PR run | `bash scripts/clippy-all-features.sh` (from the workspace root; `rustup run 1.99.1` when your toolchain is newer than the pin) | fix | 0963 |
| Waiver count | live on main (#2258) | `cargo xtask lint-baseline`: shrink-only count of `#[expect]` per crate and lint | per-PR | not measured | `cargo xtask lint-baseline` | ratchet: the count only goes down; fix a site to lower it, never raise it | 0963 |
| Duplicate code report | live on main (#2258), warn-only | `cargo xtask dup`: clone report, warn-only | per-PR, advisory | not measured | `cargo xtask dup` | judgment: read the report, fix what you added; it does not block | 0965 |
| zizmor ratchet | live on main (#2277 hardened the checkouts, #2280 added the ratchet) | Workflow files against a baseline of accepted zizmor findings that only shrinks; a finding the baseline does not accept is red. Not counted: `self-repository` findings on `./.github/actions/*` local actions (every Rust job uses `setup-rust-ci`); a `./.github/workflows/*` reference still counts. A recall test (`scripts/tests/fixtures/zizmor-seeded/seeded.yml`, never run, outside `.github/`) requires the pinned zizmor to still report a seeded template injection, `pull_request_target` trigger, unpinned third-party action and default credential persistence, by rule id | per-PR, path-filtered to `.github/**` | 10 s | `ZIZMOR="pipx run zizmor==1.33.1" python3 scripts/zizmor_ratchet.py check` (`update` only to keep a gain) | fix the workflow; ratchet: never add a baseline entry to pass, `update` may only remove entries | 0980 |
| Gitleaks | live on main (#2281) | Secrets in the PR's own commits (a digest-pinned gitleaks); findings are redacted; a PR that adds a `.gitleaksignore` or an inline allow marker is red; the same job first runs the scanner's own test (a planted token must be found), which fails rather than skips when the binary is missing (`GITLEAKS_REQUIRED=1`) | per-PR | about 11 s | `bash scripts/install-gitleaks.sh` once, then `scripts/gitleaks-scan.sh origin/main HEAD`; `make test-gitleaks-scan` | fix: remove the secret and rotate it; a false positive is exempted in `.gitleaks.toml` by its own reviewed change | 0981 |
| Dependency sources | live on main (#2353; judged by the merge base's `deny.toml`) | Every dependency in `Cargo.lock` comes from crates.io; a git or alternative-registry source is red (`deny.toml` `[sources]`) | per-PR when a manifest, the lock, `deny.toml` or the installer changes | seconds after the installer | `cargo deny check sources` (`bash scripts/install-cargo-deny.sh` once) | fix; a deliberate new source needs an `allow-git` or `allow-registry` entry and its reason | 0989 |
| Advisories introduced by a PR | live on main (#2362) | `cargo deny check advisories`, kept to findings on packages the PR adds or whose version it changes against the merge-base `Cargo.lock`; older advisories stay with the weekly scan; judged by the merge base's `deny.toml`, so a PR's own `ignore` entry does nothing | per-PR when a manifest, the lock or `deny.toml` changes | seconds after the installer | `python3 scripts/advisories_new.py --base origin/main` (`make test-advisories-new` for its tests) | fix (upgrade the package) or, deliberately, land an `ignore` with a reason in its own reviewed PR | 0989 |
| Public API semver and C ABI diff | live on main (#2233) | `cargo semver-checks` over the published crates the change can affect (a crate owning a changed file plus its workspace dependents; a root `Cargo.toml` or toolchain change selects all), against the merge base, never the base tip; `relate.h` diff classified additive or breaking | per-PR (semver: ready PRs touching `relate/`; C header: every PR); `api-semver-warm` writes the job's `semver-v1` cache from main | C ABI 10 s; semver 1 s when no published crate is affected, about 1.5 to 2.5 min warm for one crate (local); 11m41s before the scoping and cache | `make semver` (`BASE=<ref>`, `SEMVER_ALL=1`); `scripts/check_c_abi.py` and `make test-api-gate-scripts` | fix (keep the API); a deliberate break needs escalation, then the `api-break-approved` label from a maintainer other than the author | 0960 |
| Safe mode matrix | pending (this PR) | ADR-0477 / ADR-0849 as run: a checked-in matrix of 265 statements with the outcome each must have under `safe_mode` (`refuse` for the three rules and the unique-key exemption, `allow` with the safe-off answer, `bypass` for the whole-store-write forms the rule admits today, a shrink-only list), plus a 400-scenario sample of upstream TCK scenarios run with safe mode off and on: any statement safe mode admits that answers differently is red, and each rule must still refuse something | per-PR (test shard) | under 1 s | `cargo test -p relate --test integration safe_mode_matrix` | fix the engine; a `bypass` row that starts being refused changes to `refuse` and lowers `MAX_BYPASS_ROWS`, a new bypass is never added | 0477, 0849 |
| Safe mode invariance (full) | on demand (this PR) | The same difference check over whole Gherkin corpora (26,529 scenarios from the five corpora of the spec harness): zero differences, refusals counted per rule | on demand, not per PR | about 1 min to extract the scenarios, 7 s to run (release build, 6 threads) | `make safe-invariance SAFE_INVARIANCE_FEATURES="<features/tck> ..."` | a difference is an engine defect: file it with the printed statement | 0477 |
| Crash model | live on main (#2237; the crash VFS is #2236) | Recovery and checkpoint publication over every reachable crash state of a recorded-trace VFS (INV-DUR-1, -2, -3); `EXPECTED_FAILURES` names known defects; a second tier continues each sequence after a power cut (ADR-0985); a sampled tier draws sequences of up to 10 transitions with kills inside a step and power cuts (256 cases, pinned seed, about 2 s; `SAMPLED_FAILURES` lists the defects only it reaches, shrink-only); one default-depth sweep serves INV-DUR-1 and INV-DUR-3(3); the storage proptest suites draw a pinned seed per PR (`PROPTEST_RNG_SEED` rotates it nightly) | per-PR (test shard); deeper nightly (`RELATE_CRASH_DEPTH=5`) | 81 s plus 2 s doc-tests, in the storage Test shard | `cargo test -p relate-storage` (the `recovery_crash_exhaustive` binary) | fix; ratchet: a finding outside `EXPECTED_FAILURES` is red, and a listed defect (in either list) that stops reproducing is red too, so the list only shrinks | 0966, 0985 |
| Golden stores | live on main (#2249) | Stores written by released binaries must still open and answer as recorded (the read promise of the v1.7.0 format); a modified golden file fails the hash check; every format marker the registry writes must be carried by a committed set, and every marker a set carries must stay readable (`PENDING` and `RELEASED_UNCOVERED` list the exceptions and only shrink) | per-PR (inside the test suite) | 0.6 s of test time (measured locally) | `cargo test -p relate --test golden_stores`; `cargo test -p relate-storage --lib golden_coverage` | fix the reader; never regenerate a golden from the change under test (a golden is written by a release) | 0974 |
| Fuzz smoke (planning work) | live on main (#2284) | A seeded grammar fuzzer bounds the front end's planning work by allocations per statement byte; a failing statement is shrunk by a budgeted minimiser to a paste-ready replay row; the nightly adds a walk-visit bound under the `fuzz-counters` feature and a second run seeded from the public openCypher TCK statements (`RELATE_PLAN_FUZZ_TCK_DIR`, pinned commit) | per-PR (inside the test suite); a rotating-seed nightly (with `--features fuzz-counters`) | 32 s of test time (measured locally) | `cargo test -p relate --test plan_work_fuzz` (add `--features fuzz-counters` for the walk bound) | fix the planner; a replay row for an unfixed defect is an expected failure and only shrinks | 0978, 0984 |
| C ABI fuzz (cargo-fuzz) | live nightly, report only | Two coverage-guided targets (`params_builder`, `query_params`) drive the C ABI as a C client does and must run their budget without a panic, poison or undefined refusal; a third, `seeded_defect` (feature `seeded-defect` of the detached fuzz crate), carries a crash the fuzzer must find within its budget, the lane's proof that it can catch one | the plan-work fuzz nightly workflow, job `ffi-fuzz`; cargo-fuzz 0.13.2 and one pinned nightly toolchain, used by this lane only; corpus cached from main runs only | 600 s per real target, 120 s seeded, plus build (first dispatch time in the PR) | `cd surfaces/relate-ffi/fuzz && cargo +nightly fuzz run params_builder -- -max_total_time=300` (Linux; see its README) | fix the ABI; a crash input is in the job's `ffi-fuzz-artifacts-*`; a red seeded leg means the lane cannot find a known bug: fix the lane, not the target | 0502 |
| Release dry-run, per PR | live on main (#2238, #2239, #2241) | Installer against a locally served signed release; every published crate packages; sdist and npm contents | per-PR, path-filtered to release inputs | 0.2 to 0.9 min per leg (3 legs) | `make test-release-dryrun`; `scripts/check-package.sh`; `python3 scripts/release_dryrun_packages.py all` | fix; escalate if the failure is in the release process itself | 0967, 0968, 0970 |
| Release dry-run, heavy tier | live on main (#2243) | `install.ps1` on Windows, crates built from archives, sdist installed in a clean venv | nightly, merge queue, dispatch | 0.4 to 5.7 min per leg (nightly) | `scripts/check-package.sh --verify`; the Windows leg has no local command | fix; escalate if it needs a runner you do not have | 0971 |
| Process metrics | live on main (#2389) | Not a gate: how the gates behave (red, flake, wall, main coverage, PR stages), nightly, read-only, no threshold | nightly; `workflow_dispatch` | 7.3 min on the first CI run (budget 10) | `GITHUB_TOKEN=$(gh auth token) python3 scripts/process_metrics.py`; `make test-process-metrics` | a failed read names the endpoint: fix the token or the endpoint; a deadline note means the run list grew: shrink the sample | none (a report, not a gate) |
| Memory meter oracle | live on main (#2242; ADR-0969 is on main, proposed) | Measures the statement meter against allocator peaks per operator; the per-operator ratios are reported, not asserted (the flatness assertion is its own row) | test binary in CI | about 136 s, in the engine Test shard | `cargo test -p relate --test meter_oracle -- --nocapture` | read the report; a non-flat non-breaker is a finding to fix or ticket, not a number to tune | 0969 |
| Memory flatness | live on main (#2246) | Non-breaker operators keep peak memory flat as the input grows 8x, asserted inside the meter oracle | per-PR (engine Test shard) | inside the meter oracle, about 136 s | `cargo test -p relate --test meter_oracle -- --nocapture` | a non-flat non-breaker is a finding to fix, not a number to tune | 0969 |
| Metamorphic lane | live on main | Seed queries mutated by the expand-workload operators; answers compared under each operator's relation. A divergence on a pinned seed not in `known-divergences.txt` is red; the rotating seed only files an issue | nightly (03:40 UTC) and dispatch; never a PR gate | nightly, not measured per run | `cargo build --release -p relate-cli --bin relate && python3 testing/expand-workload/skill/scripts/metamorphic_oracle.py canary --relate target/release/relate` (the canary and unit tests; the full run is the lane's job) | fix the engine bug; ratchet: known-divergences entries are removed when fixed, never added to pass a lane | [0962](../adr/0962-metamorphic-nightly-lane.md) |
| Differential corpus (engine side) | pending: ADR accepted, the corpus is not built | A generated corpus against a live Neo4j oracle; agreeing cases recorded and replayed under the regression gate | nightly oracle run; replay capped at 3 minutes per PR | n/a | none yet | follow the ADR (accepted) when the corpus lands | [0961](../adr/0961-generated-differential-corpus-live-oracle.md) |
| Cypher harness | live (ADR-0661 failing-id ratchet); error-verification ratchet, divergence registry and nightly oracle: harness, pending (harness PRs 316-318) | Cypher spec scenarios against the PR's Python wheel; a scenario main does not already fail is red; the new pieces add a shrink-only count of unverified errors and a shrink-only registry of allowed divergences | per-PR (ready), nightly | not measured here (ready PRs only) | see "Running the Cypher harness locally" below (`make setup` then `make test` in the harness repo) | fix the engine; ratchet only shrinks, in the harness repo; escalate if the baseline looks wrong | [0661](../adr/0661-spec-harness-regression-gate.md) |
| Query latency | live on main, advisory | 30 LDBC queries at SF0.1, answer-checked and timed; bands p50 <= max(1.5x, +0.5 ms), peak RSS <= 1.15x | per-PR (`linux-4-core-x86`); not a hard gate | 9.9 min | `cargo run --release -p relate-query-latency -- run --min-time 5` | see Performance below | 0245 |
| Exact work counts | report only (ADR-0992, slice 1) | Allocations, bytes requested and `db_hits` of one execution of each of the 30 queries (one worker, reused store, one warm-up), base against head; prints every count that moved and never fails on one. Becomes a gate only after the ten-run zero-variance table on Linux and macOS is in the PR that enables it. Re-freezing the baseline is a follow-up ADR; until it lands the baseline file is a maintainer act (`scripts/perf_det_compare.py` has the improvement-only check) | per-PR when ready (`ubuntu-24.04`); budget set by the first runs, hang detectors 25 min build + 10 min runs | not yet measured | `RELATE_QUERY_THREADS=1 scripts/perf_det_measure.sh . out.json` then `python3 scripts/perf_det_compare.py report base.json out.json`; the proof is the manual `perf-det-variance` lane (10 runs per platform, `scripts/perf_det_variance.py`) | read the table; an unexpected rise is a regression to fix, a drop is an improvement to keep | 0992 |
| CI gate | live on main (#2268) | One aggregate check in `ci.yml` for a branch ruleset to require, so a skipped or cancelled lane cannot read as green | per-PR | seconds (an echo job behind the lanes) | none (a CI-side aggregate; read its job summary) | escalate: it decides what GitHub enforces | 0976 |
| wasm host-stack budget | live on main (#2322; per-construct calibration #2356) | Every construct in the parser's recursion inventory (`relate-parser/tests/recursion-inventory.tsv`), nested to its budget cap, runs clean on a 440 KB host stack (`--stack-size=440`) and is refused by the budget one level past it and at 499, one process per probe, against the shipped wasm-opt bundle; mixes of two kinds at the budget edge hold; the native test (per-PR, in the `relate-parser` suite) fails a recursive parser function with no inventory row and pins every construct's cap (N/N+1); also a browser test in the headless-Firefox smoke | scheduled (every 6 hours and nightly) and on manual dispatch, wasm lane of `background-cadences.yml` (not a per-PR check; run it locally before a parser nesting change) | not measured | `bash scripts/build-wasm.sh --mode release && node --test surfaces/relate-wasm/tests/host-stack.test.mjs`; native: `cargo test -p relate-parser recursion_inventory` | fix (a THROW means a frame outgrew its weight: raise the construct's weight in `relate-parser/src/stack_budget.rs`, re-pin the caps in the inventory test and update the wasm spec's limits; a new recursive parser function: add its row to the inventory) | [0982](../adr/0982-wasm-host-stack-budget.md), [0990](../adr/0990-wasm-budget-weights-per-construct.md) |
| wasm dead-module latch | live on main (#2332) | After a forced panic and after a bare trap, every later call (same handle, another handle, a new open) is refused with the `engine poisoned` message, never run; the unit tests cover the state machine natively | scheduled (every 6 hours and nightly) and on manual dispatch, wasm lane of `background-cadences.yml` (not per-PR; run it locally before a change to the wasm bindings) | not measured | `RELATE_WASM_CARGO_FEATURES=trap-probe BUILD_WASM_OUT_DIR=/tmp/pkg-probe bash scripts/build-wasm.sh --mode release && RELATE_WASM_PKG=/tmp/pkg-probe node --test surfaces/relate-wasm/tests/dead-module.test.mjs`; native: `cargo test -p relate-wasm liveness` | fix (a method that skips the entry guard, or a handle path that borrows before it) | [0982](../adr/0982-wasm-host-stack-budget.md) |
| Constraint write paths | pending (this PR) | Every constraint kind (unique, node key duplicate and missing, existence, property type, label existence, source and target label; node and relationship forms) against every statement shape that can bring a violating entity in (`CREATE`, `MERGE`, `UNWIND … CREATE`, `CALL { … } IN TRANSACTIONS`, `LOAD CSV … CREATE`, an explicit transaction, `apoc.create.addLabels`; 84 cells, the seven relationship kinds having no add-labels form) and every statement that breaks an existing entity (`SET n.p = dup`, `SET n.p = null`, `REMOVE`, `SET n = {..}`, `SET n += {..}`, `SET n:L`, a wrong-typed `SET`; 43 cells), and after a reopen from the WAL and from a checkpoint, and two transactions open at once writing the same key value (create and `SET`, the four duplicate-capable kinds): exactly one commits and the other gets `Conflict`, and an import row (the `MERGE … SET n += row.props` statement `relate push` writes) that collides with a destination row on a constraint the MERGE key does not cover (4 cases). Recorded negative results, no cell by design: follower apply and checkpoint replay record state (ADR-0439), so there is no refusal to assert; `relate push`'s own writes go through the constraint-keyed MERGE, so the collision case above is the reachable import failure; admission against the ADR text is already differential-tested over random op sequences in the executor's `constraint_keys` property tests, and a facade-level copy would be a second harness. Each cell refuses with `ConstraintValidationFailed` (the same text as the plain `CREATE`) and the graph read back is unchanged. `matrix.rs` keeps the exact per-trigger texts | per-PR (the `relate` integration binary) | in the `relate` test lane | `cargo test -p relate --test constraint_validation` | A cell admits a violating write: a real defect, file it with the cell's name; never delete the cell | ADR-0172, ADR-0439 |

A pending row's ADR is unlinked: it lands with its PR and is not on main
yet. Look it up by number once merged.

## Before you open a PR

Run in this order, cheapest first. Do not open a PR (draft included) with a
red one. `make verify-local` runs 1 to 3, then the cheap ratchets that exist on
your tree (zizmor needs `pipx`; gitleaks runs once its PR is on main), and the workspace lint (4) with `WITH_CLIPPY=1`; a gate
that is not live on main yet is run only when your PR touches what it
covers.

1. `python3 scripts/check_adr_numbers.py --base origin/main` (ADR or PR-title changes)
2. `cargo fmt --all --check`
3. `cargo xtask check-guards --base origin/main`: every repository guard from one table (boundaries, shape, unsafe, invariants, gate-change, dup, lint-baseline); `--list` names them, `--only NAME` runs one, none stops the others
4. `cargo clippy --workspace --all-targets --exclude relate-python -- -D warnings` (use `rustup run 1.99.1` when your toolchain is newer than the pin)
5. The touched crates' test suites, and the final gates in `AGENTS.md`.
6. For engine changes that touch the Cypher language or results, the Cypher harness locally (below).
7. `.github/scripts/stellar-prep.sh local` (the full round) before the push that opens the PR.
8. For engine changes, the local latency A/B under Performance.

Fetch first (`git fetch origin`): the ratchets compare with `origin/main`,
and a stale base gives a wrong answer. Long runs sit under `timeout`;
`verify-local` does it for you (`GATE_TIMEOUT`, default 900 s per gate).

### Running the Cypher harness locally

The harness is the private repo `relatedb/relate-cypher-compat-private`,
cloned next to the engine. It runs Neo4j's Cypher scenarios in-process
against a release wheel of your engine tree.

    cd ../relate-cypher-compat-private
    RELATE_CHECKOUT=<your engine worktree> make setup   # venv + release wheel; rebuilds when the engine commit changes
    make test                                           # everything
    make tck                                            # or relate-tck, cip-eval, correctness, ...
    .venv/bin/behave features/<path>                    # one path
    make report                                         # scripts/generate_report.py -> reports/summary.json

Compare failing ids against the baseline the way CI does, from the engine
checkout: `python3 scripts/spec-harness-gate.py <harness>/reports/summary.json
--baseline <harness>/baselines/engine-main.json`. CI
(`.github/workflows/spec-harness.yml`) runs on ready PRs only (drafts
skip, a docs-only diff exits early), pins the harness to the baseline's
recorded revision, runs with `RELATE_ENGINE_PAIR=in-memory,local`, and
reports coverage as a traffic light that never fails a build; only the
failing-id gate does.

## When a gate is red

- **GitHub does not enforce these checks.** At the time of writing the
  only ruleset on `main` blocks deletion and force-push; no status check
  is required by GitHub. A "required" check such as the ADR-0661 gate is
  enforced by process, the merge bar in `AGENTS.md`. A red gate is never
  merged over, even though GitHub would allow it.
- **A ratchet or allowlist only ever shrinks.** Never add an entry, a
  baseline line, a `known-divergences` row or an `EXPECTED_FAILURES` item
  to make a PR pass. Removing an entry you made obsolete is the only edit.
- **A gate a PR cannot fix is escalated, never bypassed.** If the finding
  is outside your change, a false positive, or needs a decision (a
  deliberate API break, a layout change, a baseline that looks wrong),
  stop, say so on the PR, and ask the owner. Do not skip, disable, retag
  or `--no-verify` it.
- **A red check is never worked around by editing the gate in the same
  PR.** A change to a gate, its allowlist, its thresholds or its workflow
  is its own PR with its own ADR, reviewed apart from the change it
  would excuse. An in-place `#[expect(lint, reason)]` waiver, where a gate
  allows one, is the only edit that rides with the code, and it is counted.
- **A label is not yours to apply.** `api-break-approved` counts only from
  a maintainer who is not the PR author.
- A timeout (exit 124) is a red result. Investigate a hang or a wrong-sized
  run; do not raise the budget to get past it.
- A nightly gate that goes red on main is fixed or ticketed by whoever sees
  it first; a PR does not hide it.
- Before churning code on a finding, check it against the tree: a ledger
  can re-report a resolved finding.

## Performance

The per-PR `query-latency` job is advisory. GitHub runner CPUs vary, so
the result flips between runs on the same code; do not read a single red
or green as signal, and do not tune a band to quiet it.

Any PR that changes engine code, including `.clone()` rewrites, runs a
local interleaved A/B before it is marked ready: build main and the PR,
and alternate

    cargo run --release -p relate-query-latency -- run --min-time 5

on the same machine, main then PR, for 3 rounds. Note `uptime` per run.
Put the per-query table (main p50, PR p50, ratio) in the PR body. A
regression beyond the ADR-0245 bands is a fix, not a note. See
[`query-latency.md`](query-latency.md) for the loop and the syntactic
cliffs to check.

A deterministic instruction-count gate is planned; until it lands, the
local A/B is the evidence.
