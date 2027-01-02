# PR checks: what runs on a pull request

Which GitHub Actions workflows a pull request triggers, and what changes
between a draft and a ready PR. The policy is in `AGENTS.md` ("Branching
and pull requests": open as draft, the fast gate, the flip). This page is
the map. The lanes inside `ci.yml` are described in
[`ci-lanes.md`](ci-lanes.md); each workflow file's header comment is the
source of truth for its own trigger, and this table is maintained by hand,
so re-check it against the files when it matters.

## Draft against ready

- **Draft PR:** the fast gate. `ci.yml` runs with `full_ci=false`: change
  detection, changelog placement, ADR numbers, link check, fail-fast
  replay, `Draft smoke (light unit lane)` (fmt and clippy plus the light
  crates' unit suites) and `Jepsen harness sanity` (compose config only).
  The three opencode reviews, `pr-classify` and `pr-review-map` run too.
- **Ready PR:** the full matrix on top: lint, the sharded tests, OS sweeps,
  feature bundles, Bolt and client smokes, corpus, memory, loadtest gates,
  `Merge compiles (the tree that lands)`, plus `load-perf` and
  `spec-harness`.
- **Dependabot PR (ADR-1050):** a draft for CI purposes until a maintainer
  applies the `full-ci` label. Dependabot cannot open a draft, so the
  workflows read one predicate instead of the raw draft field: a draft, or
  a PR authored by `dependabot[bot]` without `full-ci`. Without the label it
  gets the fast gate, on open and on every rebase; `CI gate (draft)` is its
  gate name. Applying `full-ci` is the flip: the `labeled` event starts the
  full matrix. The label is not a merge authorization. `.github/dependabot.yml`
  never lists it under `labels:` (`cargo xtask check-dependabot-labels`, one
  of `check-guards`), or Dependabot would apply it itself.
  The expression is one canonical string repeated verbatim in `ci.yml`,
  `spec-harness.yml`, `load-perf.yml` and `dotnet.yml` (`perf-det.yml` is called by `ci.yml` behind it);
  `scripts/tests/test_ci_draft_predicate.py` holds it and fails any copy that
  drifts or any raw read of the field elsewhere. `sqlite-gate.yml`,
  `bench-dispatch.yml` and `loadtest-pair.yml` keep the raw field: each runs
  only when a maintainer applies its own lane label, which is already the
  explicit request.
  A `labeled` event that is not `full-ci` on a Dependabot PR (every other
  label, and `full-ci` on anyone else's PR) starts nothing: its run group
  carries a `-label` suffix, so it never cancels a run in flight, and every job
  of the gated workflows reports under a `(label event)` name (its gate as
  `CI gate (label event)`), never under a name a real run uses.
  **The normal route is the batch flow:** a run triggered by Dependabot gets
  only Dependabot's secrets, so the review bots and the spec harness are red
  on a Dependabot PR even with `full-ci`. A maintainer or agent batch PR off
  `main` runs the real matrix with the repository's secrets; the individual
  PRs are closed as included. `full-ci` on one is for a single urgent bump,
  and its secret-needing lanes are expected red: a reason to batch, never to
  merge over them. A security update waits for the label too; the alarm is the
  nightly advisory scan (ADR-1041), which does not depend on a PR.
- **Main push (ADR-1029):** the fast lane only: `Main compiles` (the merged
  tree's `cargo check`) and `Main guards` (every repository guard, `cargo
  xtask check-guards --base <the push's parent>`, plus `cargo fmt --all
  --check`) run on every push to main with no path filter. Every other job
  already passed on the PR head, so nothing else runs, and no later push
  cancels it: each merge shows its own result in about three minutes.
- **Main hourly:** the full matrix runs at :07 every hour on main (never
  cancelled), exits early as `CI gate (hourly, nothing new)` when `HEAD` has
  not moved, and a red run files an issue on its first red
  (`hourly-red-alert`). It never blocks a pull request. It also runs the
  `sqlite-gate` and `load-perf` reporting lanes (ADR-1058): neither starts on a
  push to main, neither is in the CI gate, and both wait for the hourly run's
  early exit.
- **The flip** (`ready_for_review`) starts the full matrix. Run groups carry
  a `-draft` suffix while a PR is a draft, so the flip does not cancel the
  draft run still in flight; a new push in the same state cancels its
  predecessor.
- **Lint** and **Lint (all features)** (ready PRs) run in parallel: the first is
  fmt, workspace clippy with default features and the xtask gates; the second
  is workspace clippy with every non-Vortex feature on (`scripts/clippy-all-features.sh`, ADR-0963), so code behind an
  optional feature is linted too. The list drops `default`, `relate-python`,
  and any feature that is, or enables, a Vortex one.
- **`CI gate`** is the aggregate check of `ci.yml` (ADR-0976): it waits for
  every other job of the workflow, passes when each succeeded or was skipped
  and fails when any failed or was cancelled. It is the one name a ruleset
  can require for `ci.yml`; jobs of other workflows (spec harness, the
  reviews) stay separate contexts. A draft's run reports as `CI gate (draft)`, never the
  required name.
- **Doc-only changes** skip the code lanes in `ci.yml` (`code=false`) at any
  state.

## Workflows with a `pull_request` trigger

| Workflow | Types | Paths | On a draft |
| --- | --- | --- | --- |
| `ci.yml` | opened, synchronize, reopened, ready_for_review, labeled; base `main` | all | Fast gate only (above) |
| `opencode-review-stellar.yml`, `-security.yml`, `-rust.yml` | opened, synchronize, reopened, ready_for_review | all | Run |
| `pr-classify.yml` | opened, synchronize, ready_for_review, reopened, edited | all | Runs; sets the `changelog:`, `risk:` and `complexity:` labels |
| `pr-review-map.yml` | opened, synchronize, reopened | all | Runs |
| `load-perf.yml` | opened, synchronize, reopened, ready_for_review, labeled; base `main`; called by the hourly `ci.yml` run (ADR-1058); no push trigger | everything but its ignore list | Skipped |
| `spec-harness.yml` | opened, synchronize, reopened, ready_for_review, labeled; base `main` | all | Skipped (the job gates on non-draft) |
| `loadtest-pair.yml` | labeled, synchronize; base `main`; dispatch with `pr`, or with `base` and `head` (full 40-hex SHAs on main, never both forms) | everything | Skipped; needs the `loadtest-pair` label on a same-repository PR |
| `sqlite-gate.yml` | labeled, synchronize; base `main`; called by the hourly `ci.yml` run (ADR-1058); no push trigger | everything but its ignore list | Skipped; needs the `sqlite-gate` label |
| `android.yml` | default; base `main` | Android scripts, `clients/java/**`, `surfaces/relate-ffi/**` | Runs (natives legs, AAR smoke) |
| `dotnet.yml` | opened, synchronize, reopened, ready_for_review, labeled; base `main` | `clients/dotnet/**`, `relate/**`, the FFI surface, the Cargo manifests | One host; ready runs all three |
| `release-dryrun.yml` | opened, synchronize, reopened, ready_for_review; base `main` | release and publish workflows, `distribution/**`, Cargo manifests and lockfile, the dry-run scripts | Runs (installer leg 15 min, ADR-0967; crates-closure leg 10 min, packages without compiling, ADR-0968; sdist and npm package leg 10 min, ADR-0970; the two cargo legs fetch registry dependencies in a named network step with cargo's bounded retry, and the crates-closure packaging runs offline after it) |
| `release-dryrun-t2.yml` | schedule (nightly), merge queue, dispatch, and PRs to `main` editing it | its own files, `distribution/install.ps1` | Runs on a PR only for those paths (heavier tier: install.ps1 on Windows, crates built from archives, sdist install; 45-minute budget per job, ADR-0971) |
| `mixpanel-probe.yml` | opened, synchronize, reopened, ready_for_review; base `main` | `surfaces/relate-feedback/**`, CLI telemetry | Runs (live network write) |
| `review-scripts-test.yml` | default | `scripts/**`, `.github/scripts/**` and related | Runs |
| `espidf-check.yml` | opened, synchronize, reopened, ready_for_review; base `main` | `relate/**`, the Cargo manifests and lockfile, the atomics seam script and its test, the workflow | All three jobs (the atomics source guard and the ESP32-S3 and ESP32-P4 compile jobs) are skipped and run when the PR is ready. No `labeled` trigger, so the jobs keep static names and a Dependabot PR's `full-ci` label does not start them (the next push does) |
| `zizmor.yml` | default | `.github/**`, `scripts/zizmor_ratchet.py` | Runs (static scan, about a second; fails on a finding the baseline does not accept, ADR-0980) |
| `gitleaks.yml` | default | all | Runs (about ten seconds; scans the PR's own commits for secrets, findings redacted, ADR-0981) |
| `third-party-licenses.yml` | default | lockfile, `deny.toml`, `about.toml`, notices | Runs |
| `vortex-lab.yml` | default | `testing/relate-vortex-lab/**` | Runs |
| `cancel-on-merge.yml` | closed | all | Cancels the PR's in-flight runs on merge, which turns pending checks into failures |

Two jobs in `ci.yml` form the public-API gate (ADR-0960): `C ABI header diff`
runs on every pull request, drafts included, and `Public API semver
(cargo-semver-checks)` runs on ready pull requests that change files under
`relate/`. Both
fail on a breaking diff unless a maintainer other than the author has
applied the `api-break-approved` label (until 2027-01-04 the author's own
label counts, ADR-1017). `ci.yml` triggers on
`labeled` only for `full-ci` on a Dependabot PR (ADR-1050), so after labelling
someone re-runs the failed job by hand. The
semver job compares only the published crates the change can affect, against
the merge base, and restores its own `semver-v1` rust-cache entry; a main push
that changes the lockfile, the toolchain or the tool pin warms that entry
(`api-semver-warm`; run it by dispatch to seed it). Locally: `make semver`
(`BASE=<ref>` to change the base, `SEMVER_ALL=1` to compare every crate).

"Default" types are opened, synchronize and reopened. A path-filtered
workflow does not run, and shows no check, when the PR touches none of its
paths. CodeQL's "Analyze" checks come from the repository's code-scanning
settings, not from a workflow file here.

## Seeing it in GitHub

- **PR page, Checks tab:** every run for the head commit, grouped by
  workflow. A draft shows the full-matrix jobs as skipped.
- **Actions tab:** the filters (Event, Branch, Status, Actor) apply to runs
  that already happened. `Event = pull_request` plus a branch shows one PR's
  runs. There is no draft filter, and the workflow sidebar cannot be
  filtered by trigger, so the table above is the only trigger map.
- **CLI:** `gh run list --event pull_request --branch <branch>`;
  `gh pr checks <PR>`.

## Keeping this current

A new or changed PR-triggered workflow updates the table in the same
change. List the current triggers with:

    grep -lE '^\s*pull_request' .github/workflows/*.yml
