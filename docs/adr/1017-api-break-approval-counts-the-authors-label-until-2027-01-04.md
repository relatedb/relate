---
type: adr
area: infra
claim: 1cb3a875329705c4a877462b5f570d75589b6dbf
date: 2026-12-22
deciders: Relate maintainers
name: 1017-api-break-approval-counts-the-authors-label-until-2027-01-04
status: accepted
tags:
  - ci
  - testing
title: Until 2027-01-04 the public API break approval counts a maintainer's label on their own pull request
REFERENCES:
  - "[[adr/0960-public-api-stability-gate]]"
---

# 1017: Until 2027-01-04 the public API break approval counts a maintainer's label on their own pull request

## Context

ADR-0960 makes a breaking change to the public Rust API or the C header
red until a maintainer applies the `api-break-approved` label after the
pull request's last push, and it refuses a label applied by the pull
request's author. While the verification gates are being built out, one
maintainer account authors every pull request in this repository. The
author rule then has no second maintainer to satisfy it, so an intended
and approved break cannot pass the lane at all.

## Decision

Until `2027-01-04T00:00:00Z`, the approval step counts the author's own
`api-break-approved` label, provided the author holds a maintainer
permission on the repository. Every other condition of ADR-0960 stays: a
human account (not a bot), a maintainer permission, applied at or after the
head's push (a later push revokes it), and a later removal supersedes it.

The cut-off is a constant in `scripts/api_gate.py`
(`SELF_APPROVAL_UNTIL`), compared with the label event's own timestamp, so
the result does not depend on when the check runs. A label applied from the
cut-off on falls back to ADR-0960's rule.

The window is this gate's alone. The shared label policy
(`scripts/label_approval.py`) takes it as an optional argument that only the
API-break gate passes; every other gate that reads a maintainer label, such
as the shard exemption table's `shard-exemption-approved`, keeps the author
rule unchanged, and `scripts/tests/test_api_gate.py` fails a gate script that
passes the window.

## Consequences

- An approved break on a maintainer's own pull request passes the lane
  until the cut-off.
- The label is the only signal the gate reads. Automated agents that act
  through the maintainer's account are told never to apply it; the gate
  cannot tell such an application from the maintainer's own, and this
  relaxation accepts that risk for its window.
- Extending the window, or replacing the author rule with a different
  separation (for example a dedicated automation account), is a new ADR.
