---
type: adr
area: infra
claim: bab9dfc779a06d6c31cd78c8550b69e1a334fa3c
date: 2026-12-22
deciders: the maintainers
name: 1016-release-notes-credit-the-reporters-whose-issues-were-fixed
status: accepted
tags:
  - ci
  - release
title: Release notes credit the reporters whose issues were fixed
REFERENCES:
  - "[[adr/0124-release-notes-automation]]"
  - "[[adr/0618-release-notes-corpus-and-area-groups]]"
---

# ADR-1016: Release notes credit the reporters whose issues were fixed

- **Amends**: [ADR-0618](./0618-release-notes-corpus-and-area-groups.md)

## Context

The project takes no outside pull requests (CONTRIBUTING.md): a change
from outside arrives as a GitHub issue, and the maintainers write the fix.
A contributor's whole contribution is therefore the report, and the
published release notes name none of them. A reporter whose issues were
fixed within days told us a hat tip in the notes would be appreciated, and
would show their involvement in the project without a pull request.

Linking a fix to its report cannot be the source: only a handful of merged
pull requests carry a closing keyword (`Fixes #N`), because most fixes here
close their issue by hand. A harvest of closing references would credit
almost nobody.

## Decision

**Every release's notes end with a deterministic thank-you block naming the
outside reporters whose issues were resolved in the release.**

1. **Source.** An issue counts when it was closed as completed between the
   previous release tag's commit date and this tag's. The first release
   counts every issue closed up to its tag. Closed as not planned, and
   issues closed outside the window, do not count.
2. **Who.** Bots, and the logins in `.github/release-notes-thanks-exclude.txt`
   (the maintainers, whose own issues are not credited, and anyone who asked
   not to be named), are excluded.
   Everyone else is credited once, by GitHub handle, with their issue
   numbers.
3. **Shape.** `## Thank you to our reporters`, one sentence giving the
   number of issues and of people, then one line per person ordered by
   issue count: `- @login: #12, #31`. No issue titles. With nobody to
   credit, no block is emitted.
4. **Built by a script, not the model.** `release-notes-thanks.sh` runs in
   the trusted step, validates each login against GitHub's handle grammar,
   and writes only the login and the issue number. The agent neither
   writes nor edits the block, and no untrusted issue text reaches the
   release body. A `gh` failure fails the run, as the corpus harvest does.
5. **Placement.** The workflow appends the block to the generated notes
   inside the prepended `## Release notes` section, after the output guard
   has judged the agent's notes.
6. **Co-authorship (process, in AGENTS.md).** When a reporter supplied the
   diff, the failing test or the root cause that the fix is built on, the
   fixing pull request carries a `Co-authored-by` trailer for them, using
   their GitHub noreply address. Reporting alone is credited in the notes,
   not in a trailer.

## Alternatives considered

- **Credit by closing references (`Fixes #N`)** — rejected: it would miss
  nearly every external report here.
- **Let the generator write the thanks** — rejected: it would put issue
  text, which anyone can write, in front of the model and the published
  page; a script that emits only validated handles and numbers has nothing
  to inject.
- **Credit only reporters of issues a pull request closed** — rejected for
  the same reason as the first: linkage is absent for most fixes.
- **Role-based exclusion (GitHub `MEMBER`/`OWNER`)** — rejected: members of
  the organisation who file outside-the-team reports are exactly who the
  block should thank; an explicit exclusion list says who is left out.

## Consequences

One extra `gh issue list` call per release run. Every reporter is
credited by their public GitHub handle in a public page; a reporter who
does not want it asks in their issue and is added to the exclusion list.
"Closed as completed" can include a question answered rather than a defect
fixed; the wording says "fixed" and the maintainers close accordingly.
