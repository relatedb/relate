---
type: adr
claim: 9d7940bb8c18389ee3ce4abbcc1a8a9bde28fd5c
area: infra
date: 2026-12-28
deciders: Relate maintainers
name: 1058-the-sqlite-gate-and-load-perf-lanes-run-in-the-hourly-full-run
status: accepted
tags:
  - ci
  - testing
title: The SQLite gate and the load-perf lane run in the hourly full run, not on every push to main
REFERENCES:
  - "[[adr/0482-spec-harness-coverage-lane]]"
  - "[[adr/1029-push-to-main-rechecks-only-what-a-merge-can-break-and-the-full-matrix-runs-hourly]]"
  - "[[adr/1053-the-ci-gate-waits-for-the-perf-det-exact-work-counts]]"
---

# 1058: The SQLite gate and the load-perf lane run in the hourly full run, not on every push to main

## Context

ADR-1029 made a push to `main` run one fast lane and moved the full matrix to
an hourly run. Two standalone workflows kept a `push: main` trigger of their
own and so were left outside that decision:

- `sqlite-gate.yml`: the engine wheel built from the head and measured against
  SQLite (k-hop and co-change shapes). It takes 15 to 22 minutes, most of it a
  cold build, for a measurement of about 18 seconds.
- `load-perf.yml`: the 1M-node, 1M-relationship load, three rounds on the
  loadtest runner class. It takes 5 to 10 minutes.

Both are reporting lanes (ADR-0482 §4): a ratio or a round never fails the
build, only a run whose report cannot be read does. Over the last twelve push
runs of each, three of the SQLite runs and one of the load-perf runs were
cancelled by the next push and gave no number at all, and every merge started
both again. On a runner class shared with the matrix, a measurement started by
every merge competes with the next merge's own jobs.

## Decision

1. **A push to `main` no longer starts either workflow.** Their `push` trigger
   is removed.
2. **The hourly full run of `ci.yml` calls both**, as the reusable workflows
   they now also are (`workflow_call`), in the jobs `sqlite-gate` and
   `load-perf`. They run on the schedule and on a manual dispatch of `ci.yml`,
   and only on `relatedb/relate`. They sit behind the hourly run's early exit:
   when `HEAD` has not moved since the last scheduled run, neither starts.
3. **Pull requests are unchanged.** The SQLite gate still runs on a ready pull
   request that carries the `sqlite-gate` label; `load-perf` still runs on a
   ready pull request (ADR-1050's draft rule). Each keeps its manual dispatch.
4. **Neither is part of the CI gate.** The aggregate's `needs` list does not
   contain them, so a number never blocks a merge, as before. The hourly red
   alert (ADR-1029 §4) waits for both and reads their verdict with the rest of
   the run, so an unreadable report files an issue on its first red.
5. **The token is passed by name.** The SQLite gate reads a private repository
   with one secret. The caller passes that secret and no other
   (`secrets: BENCHMARKS_READ_TOKEN: …`), never `secrets: inherit`, so the
   token reaches this one called workflow and nothing else in the run. A run
   without the token keeps the existing behavior: a warning, and the gate
   steps are skipped.

## Consequences

- **Gain.** At most 24 runs of each a day, and none when nothing merged,
  against one per merge (about 140 a day at ADR-1029's sample rate), none of
  them cancelled by a later push. Runner minutes and queueing on the loadtest
  class fall accordingly.
- **Loss, stated.** A number no longer belongs to one commit. An hourly run
  measures the newest `HEAD`, which can carry several merges, so a ratio or
  round that moved is bisected within the hour (the run names the commit it
  measured) instead of read off the merge that caused it. A pull request
  reaches both numbers before it merges where it opted in, which is where a
  single change is attributable.
- **Wall time.** Both jobs run in parallel with the matrix. The hourly run's
  wall time grows from about 17 minutes to about the SQLite gate's 22, well
  inside the hour.
- **Unchanged.** The merge bar, the `CI gate` check, the ruleset, and the
  reporting-only rule for both lanes.

## Alternatives considered

- **Add a `schedule` trigger to each workflow.** Rejected: each would run every
  hour whether or not `HEAD` moved, carry no shared red alert, and a second
  cron would drift from the one the matrix uses.
- **Run them nightly.** Not needed: both fit the hourly run with room, and a
  number a day old attributes a regression to up to a day of merges.
- **Keep the push trigger and cancel superseded runs.** Rejected: it is what
  failed already, since a measurement cancelled by the next push gives no
  number.
- **`secrets: inherit`.** Rejected: it hands every repository secret to the
  called workflow for the sake of one.
