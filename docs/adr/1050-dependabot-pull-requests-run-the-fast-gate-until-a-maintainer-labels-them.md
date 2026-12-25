---
type: adr
area: infra
claim: 852387dae8f5ec4d6aedb4baedb9d99b976edca6
date: 2026-12-25
deciders: Relate maintainers
name: 1050-dependabot-pull-requests-run-the-fast-gate-until-a-maintainer-labels-them
status: proposed
tags:
  - ci
  - supply-chain
  - dependabot
title: Dependabot pull requests run the fast gate until a maintainer labels them
REFERENCES:
  - "[[adr/1041-a-nightly-advisory-scan-covers-every-dependency-ecosystem-the-repository-ships]]"
---

# ADR-1050: Dependabot pull requests run the fast gate until a maintainer labels them

## Context

The pull request policy opens every PR as a draft: a draft runs the fast
gate (change detection, the repository guards, the light smoke lane, the
three reviews) and the flip to ready starts the full matrix.
[`docs/testing/pr-checks.md`](../testing/pr-checks.md) tables which
workflow does what on a draft.

Dependabot cannot open a draft pull request; the service has no option for
it. Each of its PRs therefore starts the full matrix on open and again on
every rebase. One week's bumps were thirteen full matrices, several of them
for changes that one batch run covers.

Which workflows treat a PR as a draft is decided in several places: `ci.yml`
derives `full_ci` from `github.event.pull_request.draft`, and
`spec-harness.yml`, `dotnet.yml`, `loadtest-pair.yml` and others gate their
jobs on the same field. A draft's concurrency group carries a `-draft`
suffix, so the flip does not cancel the draft run in flight.

Runs triggered by Dependabot receive only the Dependabot secret store, not
the repository's. The review bots and the spec harness, which need those
secrets, fail on a Dependabot PR whatever its draft state.

## Options

1. **Convert on open.** A `pull_request_target` workflow converts a
   Dependabot PR to a draft when it opens. It races: the full matrix started
   by the same `opened` event is already running, and a status change does
   not cancel it, by design. Making it reliable needs a second mechanism
   that cancels the in-flight run, and a Dependabot rebase reopens the
   question.
2. **Treat it as a draft until labelled.** One predicate, "draft for CI
   purposes": `draft == true`, or the author is `dependabot[bot]` and the PR
   does not carry the `full-ci` label. It is computed once, where `full_ci`
   is decided, and every draft-gated workflow reads that result, not the raw
   field. The workflows add the `labeled` type, so applying `full-ci` starts
   the full matrix the way the flip does. Nothing races: a Dependabot PR
   never starts the heavy lanes unless a maintainer asks.
3. **Do nothing.** Grouped updates cut the PR count, but each remaining PR
   and each rebase of it still pays a full matrix.

## Decision

Take option 2.

- A Dependabot PR gets the fast gate on open and on rebase. A maintainer
  applies the `full-ci` label to run the full matrix on a PR they intend to
  merge. The label is the flip, and carries no merge authorization.
- **`dependabot.yml` never attaches `full-ci`.** Its `labels:` key could
  otherwise apply the label automatically and defeat the predicate. A guard
  over `.github/dependabot.yml`, run with the other repository guards,
  fails when any entry's `labels:` lists `full-ci`. Its failure message names
  the rule and the fix: remove the label from the entry.
- **The normal path is the batch flow.** Dependabot-triggered runs get only
  Dependabot secrets, so the review bots and the spec harness are red on a
  Dependabot PR even with `full-ci`. The expected route is a maintainer or
  agent batch PR off `main`, which runs the real full matrix with the
  repository's secrets and applies the included bumps together; the
  individual Dependabot PRs are then closed as included. `full-ci` on a
  Dependabot PR is for a single urgent bump, and its secret-needing lanes
  are expected red there: that is a reason to use the batch route, never a
  reason to merge over them.

## Consequences

- The predicate lives in one place, `pr-checks.md` documents it and the
  label, and the repeated `pull_request.draft` checks cannot drift apart.
- An unlabelled Dependabot PR is never merged on a green fast gate: the
  merge bar still names the full matrix.
- **Security updates** wait for a maintainer to label them. That delay is
  acceptable because the alarm for a published advisory is the nightly
  advisory scan ([ADR-1041](./1041-a-nightly-advisory-scan-covers-every-dependency-ecosystem-the-repository-ships.md)),
  which fails on the advisory and files the issue whether or not Dependabot
  opened a PR; the Dependabot PR is the convenience, not the detector.
- Removing the label does not recall a run that has started; a new push
  re-evaluates the predicate.
- Option 1 stays available later as a refinement; it does not replace the
  predicate.
- The implementation (the shared predicate, the `labeled` trigger types, the
  `dependabot.yml` guard and the `pr-checks.md` rows) follows this ADR's
  acceptance as its own change.
