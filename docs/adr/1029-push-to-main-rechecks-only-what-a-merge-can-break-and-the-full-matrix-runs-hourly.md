---
type: adr
claim: d4167e6992416504893e791e0dfd95c683492e06
area: infra
date: 2026-12-23
deciders: Relate maintainers
name: 1029-push-to-main-rechecks-only-what-a-merge-can-break-and-the-full-matrix-runs-hourly
status: accepted
tags:
  - ci
  - testing
  - merge-bar
title: A push to main re-checks only what the merge can break, and the full matrix runs hourly
REFERENCES:
  - "[[adr/0251-test-architecture]]"
  - "[[adr/0976-one-aggregate-ci-gate-check]]"
---

# 1029: A push to main re-checks only what the merge can break, and the full matrix runs hourly

## Context

A push to `main` runs the same `ci.yml` matrix a ready pull request runs.
Every one of those jobs already passed on the pull request's head before the
merge, and the pre-merge check (`scripts/premerge-check.sh`) type-checks the merged tree. The matrix on
`main` therefore re-proves what is known, and its one new fact, whether the
merge of two individually green heads is still green, arrives twenty minutes
late.

Measured over the last 50 `ci.yml` push runs on `main` (2026-12-22 15:43 UTC
to 2026-12-23 00:17 UTC, a push every 3.3 minutes at the median, every 27
minutes at the 90th percentile):

| Outcome | Runs | Runner minutes |
| --- | --- | --- |
| Full matrix ran to the end, green | 11 | about 290 each |
| Cancelled by the next push | 34 | 2,818 (48% of all minutes, no verdict) |
| Docs-only, seven light jobs, green | 4 | a few |
| Still running when sampled | 1 | |

A full run takes 16 to 23 minutes of wall time; its critical path is the
slowest `Test` shard (median 14 minutes, maximum 20). Two jobs already do what
a merge can break and nothing else: `Main compiles` (`cargo check --workspace`,
median 61 seconds of job time) and `Main guards` (every repository guard,
median 125 seconds; it finishes a median 156 seconds after the push, queueing
included). Both had finished in 11 of the 34 cancelled runs, but a cancelled
run reports as cancelled: `main` shows no result for most commits.

The consequence is a `main` that is almost never visibly green or red right
after a merge, and half the runner time spent on runs nobody reads.

## Decision

1. **A push to `main` runs one fast lane**: change detection, `Main compiles`
   (the merged-tree type-check), `Main guards`, and `cargo fmt --all
   --check` added to it. The aggregate gate on a `main` push needs only
   those. Target: a verdict about three minutes after the push, the queueing
   of the two jobs and a warm cache included, not a full minute.
2. **No push to `main` cancels another's run.** The concurrency group of a
   `main` push carries the commit, with cancellation off, so each merge shows
   its own result. Pull requests and `claude/*` pushes keep today's
   cancel-superseded behavior.
3. **The full matrix runs on a schedule on `main`, hourly.** The scheduled run
   is the unchanged `full_ci` matrix, its concurrency group is fixed with
   cancellation off, and it exits at once when `HEAD` equals the commit of the
   last completed scheduled run. A manual dispatch runs it on demand.
4. **A red hourly run on `main` alerts on its first red.**
   `scripts/cadence_red_streak.py` already reads the recent runs of every
   workflow with a `schedule:` trigger and, per job, files or updates one
   issue and closes it on the next green; a skipped or cancelled job carries
   no verdict. The hourly run is a scheduled trigger of `ci.yml`, so the
   script sees it with no second mechanism. Two changes: the alert also runs
   at the end of each hourly run, not only in the nightly cadence, and the
   streak threshold becomes per workflow: the hourly `main` run alerts after
   one red, because a red `main` is built on within the hour, while the
   cadence workflows keep three. A run that exits early because `HEAD` did
   not move is skipped and ends no streak. A red scheduled lane never blocks
   a pull request; it is a next-working-hour fix obligation (ADR-0251 §6).
5. **The merge bar does not move.** The required `CI gate` of a ready pull
   request, the ruleset that protects it (ADR-0976) and the pre-merge check of
   the merged tree stay as they are. This decision changes what `main` re-runs
   after the merge, never what a merge needs.

## Consequences

- **Gain.** Each merge to `main` shows green or red within minutes. About half
  the runner minutes (2,818 of 5,878 in the sample) stop being spent on
  cancelled runs; an hourly matrix is at most 24 full runs a day, against
  about 140 push runs a day at the sample's rate.
- **Loss, stated.** A semantic conflict between two heads that each passed,
  one that type-checks and passes the guards but fails a test, is first seen
  by the next scheduled run: up to an hour plus the run's 20 minutes after the
  merge, with at most the merges of that hour to bisect. Today it is seen in
  20 minutes only when no later push cancels the run, which the sample puts at
  a minority of the commits.
- **Risk to watch.** A `main` that is red for up to an hour can be built on.
  The first-red issue of decision 4 is the mitigation, and the fast lane keeps the merged
  tree type-correct and guard-clean meanwhile. If the scheduled run
  goes red often, the cadence shortens before the fast lane grows.
- **Not changed.** The nightly and six-hourly cadences, the loadtest and
  perf-det gates and the release workflows keep their triggers.

## Alternatives rejected

- **Stop cancelling, keep the full matrix on every push.** Shows a result per
  merge, at about 290 runner minutes each and a queue that outgrows the
  runners at a push every 3 minutes.
- **Run the matrix only on the latest commit of a burst.** It is the current
  behavior by accident (cancellation), and it leaves the interleaved commits
  with no result.
- **A merge queue that tests the merged tree per merge.** The right long-term
  answer, and a separate decision; this one needs no new queue.

## Later references

[ADR-1053](./1053-the-ci-gate-waits-for-the-perf-det-exact-work-counts.md) keeps the `main` push trigger of perf-det in `perf-det.yml`, so "the perf-det gates keep their triggers" holds for `main`; the pull-request trigger moved into `ci.yml`, where the `perf-det` job runs on a ready pull request and never on a push to `main` or an hourly run with nothing new.
