---
type: adr
area: infra
claim: 8fe3adacae516f68d7d324f9ab712d788d756ca0
date: 2026-12-22
deciders: Relate maintainers
name: 1015-the-claims-page-lists-what-relate-promises-and-a-guard-keeps-it-true
status: accepted
tags:
  - ci
  - testing
  - verification
title: The claims page lists what Relate promises, and a guard keeps it true
REFERENCES:
  - "[[adr/0964-named-verification-invariants]]"
  - "[[adr/0999-every-verification-tool-a-gate-trusts-has-a-register-row]]"
---

# ADR-1015: The claims page lists what Relate promises, and a guard keeps it true

## Context

The verification gates table
([docs/testing/verification-gates.md](../testing/verification-gates.md))
says what each gate checks. It does not say what a user may rely on, and
nothing connects the two: a promise can sit in prose with no gate behind
it, and a gate can go live that no promise cites, so a reader cannot tell
which guarantees are enforced and which are only intended. The named
invariants ([ADR-0964](./0964-named-verification-invariants.md)) cover
engine properties, not the user-facing promises built on them.

## Decision

1. **One claims page.** `docs/claims.md` is the list of what Relate
   promises its users, in two parts: a table of claims that no gate
   backs, each with a disposition, and per-component claim blocks.
2. **What a claim block carries.** Each block has three parts, in this
   order: **Claims** (what a user may rely on), **Backed by** (the gates,
   accepted ADRs and tests that enforce it), **Not claimed** (what the
   promise deliberately does not cover). A claim with no gate is listed
   as not backed with a disposition (`open`, `tests only` or
   `partly backed`); it is never dropped or reworded to pass.
3. **Three citation forms**, so a reader and the guard can both follow
   them: `[gate: <row name>]` for a row of the gates table,
   `[ADR-NNNN <status>]` for an ADR with the status it really has, and
   `[test: <path>]` for a test file.
4. **Every gate row marked live on main is cited.** A row whose status
   reads live must be cited by at least one block; a gate the page
   never mentions is a promise nobody reads. A repository rule (a
   hygiene gate) is cited in the page's repository-process block.
5. **`cargo xtask check-claims` is the guard.** It runs in the guard
   table with the other repository guards, on the pull request and on
   every push to main. It fails when a cited gate is not a table row, a
   cited ADR is missing or has another status than printed, a cited test
   path does not exist, a live gate is cited nowhere, a claim block lacks
   one of its three parts, a not-backed row has no disposition, or the
   files it reads are malformed (a missing heading, an empty table).
6. **Failure and escalation.** Each finding names the exact line to add
   and where, and why. A failure is fixed by correcting the page or the
   gate row, never by weakening the check. Whether a claim is made at
   all, or may be dropped, is the maintainers' decision.

## Alternatives considered

- **Prose in the gates table.** Rejected: the table is per gate; a
  promise spans gates, and a missing citation has no row to fail on.
- **A claims page with no guard.** Rejected: it drifts the day a gate is
  renamed or a status flips; an unchecked page is the problem it replaces.
- **Cite only gates, not ADRs and tests.** Rejected: an accepted ADR or
  a single test is often the whole backing of a promise.

## Consequences

- A PR that flips a gate to live also cites it on the claims page, in
  the same change; the guard says exactly what to add.
- A reader can see which promises are enforced, which are tests only and
  which are open.
- The guard reads two documents and the ADR frontmatter; it carries no
  engine dependency.
- A gate that exists but backs no claim is visible as uncited, which
  prompts either a claim or a question about the gate.
