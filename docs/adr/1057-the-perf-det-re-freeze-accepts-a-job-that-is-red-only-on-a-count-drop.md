---
type: adr
claim: 3b120eb8e6790669bbcbff72d0d6f5dec3c623dd
area: infra
date: 2026-12-27
deciders: Relate maintainers
name: 1057-the-perf-det-re-freeze-accepts-a-job-that-is-red-only-on-a-count-drop
status: accepted
tags:
  - ci
  - testing
  - merge-bar
title: The perf-det re-freeze accepts a job that is red only on a count drop
REFERENCES:
  - "[[adr/0992-deterministic-hash-measurement-feature]]"
  - "[[adr/1006-the-perf-det-re-freeze-reads-the-pull-requests-own-counts-and-runs-none-of-its-code]]"
  - "[[adr/1053-the-ci-gate-waits-for-the-perf-det-exact-work-counts]]"
---

# 1057: The perf-det re-freeze accepts a job that is red only on a count drop

## Context

[ADR-1006](./1006-the-perf-det-re-freeze-reads-the-pull-requests-own-counts-and-runs-none-of-its-code.md)
lets the author of an improving pull request dispatch `perf-det-freeze`,
which takes the counts of the newest **successful** `perf-det` run for the
head and commits them as the new baseline. The gate step of the check
([ADR-0992](./0992-deterministic-hash-measurement-feature.md)) fails a drop
too: "a count DROPPED ... the baseline must move with it". So a pull request
whose only difference from the baseline is a drop never has a successful
perf-det job, the freeze finds no run, and the documented way to commit an
improvement cannot start. The counts artifact is uploaded on every run
(`if: always()`), so the numbers are there; only the selection refuses them.

## Decision

1. **The check is unchanged.** The gate step still fails a drop, a rise and a
   count that cannot be compared, in both directions, as ADR-0992 and
   ADR-1053 say. Nothing about what the check measures or when it fails moves.
2. **The freeze accepts one more kind of run.** When no run of the head has a
   successful perf-det job, it falls back to the newest run whose perf-det job
   failed and whose step rows show the gate step as the only failed step: every
   other step finished green or skipped, the counts upload included. The
   report-only base measurement is ignored, as the workflow already does.
3. **The plan proves the red was a drop.** For such a run the plan recomputes
   the comparison from the artifact against the default branch's committed
   baseline, as it always does, and refuses unless there is at least one move
   and none of them is a rise. A job that failed before the gate, a gate red
   with counts that equal the baseline, and a rise all end in a refusal that
   names the fix and the escalation.
4. **The trust boundary of ADR-1006 holds.** The freeze still runs none of the
   pull request's code and trusts only the counts artifact and its own
   recomputation; the step rows only select which run's artifact to read. A
   forged artifact can still only lower the baseline, and the next honest
   run fails the gate on the forged number, as before. The maintainer path
   (a harness file touched, or a regression) is untouched.
5. **A green job still wins.** A run with a successful perf-det job is chosen
   before any red one, so a pull request with a green run behaves exactly as
   it did.

## Consequences

- An improvement-only pull request can be re-frozen in the documented flow:
  dispatch `perf-det-freeze` for the pull request, then push a new commit so
  the check re-measures against the moved baseline and goes green.
- The freeze reads one more field of the jobs API (the step rows). If GitHub
  returns none, the red job is not accepted and the refusal says what to wait
  for.
- The gate step's name is now a contract between `perf-det.yml` and the
  freeze; a test pins it so a rename cannot silently turn the fallback off.

## Alternatives considered

- **Make the gate pass a drop.** Rejected: a drop must move the baseline in the
  same pull request, which is what the gate enforces (ADR-1006).
- **Accept any red job whose artifact exists.** Rejected: a build or answer-check
  failure would then reach a baseline commit; the failure must be provably the
  drop.
- **Read the gate step's log for its message.** Rejected: log text is not a
  stable interface and the artifact recomputation already proves the drop.
