---
type: adr
area: cypher
claim: 74f413d100316c68f6ed7ea913b0025b4b56c83a
date: 2026-12-13
name: 0919-graduate-path-concatenation
status: accepted
tags:
  - dialect
  - cypher
title: Graduate path concatenation into the default dialect
REFERENCES:
  - "[[adr/0371-preview-feature-gating]]"
  - "[[adr/0637-path-construction-and-concatenation-preview]]"
  - "[[adr/0756-hidden-preview-rows]]"
  - "[[adr/0873-graduate-gql-stddev-spellings]]"
  - "[[adr/0872-path-construction-preview]]"
---

# 0919: Graduate path concatenation into the default dialect

## Context

[ADR-0637](./0637-path-construction-and-concatenation-preview.md) shipped
`p1 || p2` path concatenation behind the `path-concatenation` preview row:
while the row is off, `||` on path operands keeps the operator's
ordinary operand-type error. [ADR-0756](./0756-hidden-preview-rows.md)
later hid the row and reopened it as a listed opt-in. The runtime
semantics — the shared-boundary join, null propagation, the
malformed-path rejection on mismatched boundaries — have been stable
since, and the reference product now answers the operator as ordinary
Cypher 25 dialect, so the gate hides a finished feature.

The reference also types the operator during semantic analysis, which
the preview-era engine did not: a statically-known operand outside the
operator's domain is a compile-time mismatch, a wrong-typed bound
parameter is rejected before the operator runs, and only operands whose
type no static rule can see (a dynamic map lookup, a runtime-typed
variable) fail per row. Graduating the name without completing that
typing would leave the engine answering runtime errors where the
reference answers compile-time ones.

## Decision

Graduate `p1 || p2`: delete the `path-concatenation` registry row and
its `PreviewFeature` variant. Path concatenation is default dialect —
two paths that share a boundary node join with the node kept once, a
null operand propagates, and mismatched boundaries keep the
malformed-path rejection (`22G0Z`) — with no opt-in in any preview
source. This is [ADR-0371](./0371-preview-feature-gating.md)'s
graduation shape, as [ADR-0873](./0873-graduate-gql-stddev-spellings.md)
exercised it: an ungated feature has no row.

The operator's completed static and runtime semantics:

- **`||`'s operand rule** is one scoped, parameter-aware pass
  (relate-front, riding the static-argument walk) — the one home of the
  rule; the env-less literal battery carries none of it, because
  neither a binding nor a parameter is decidable from operand text
  alone. A decided left outside the operator's signature
  (`PATH, STRING or LIST`) is itself rejected; a decided in-signature
  left narrows the right to its own kind; a property read — statically
  the property value domain, never a path or an entity — narrows the
  right to `STRING or LIST` as a left and answers `ANY` as a right
  against a path left; null rescues, and beside a null left the right
  is judged against the full signature; a caller parameter is judged by
  its bound kind and named by the parameter sentence. Sentences carry
  the `InvalidConcatenationOperand` kind (the `TypeError` class the
  operator's operand mismatch keeps on every layer) with UPPER kind
  names: `Type mismatch: expected to be <set> but was '<kind>'.` and
  `Invalid input '<kind>' for parameter: <name>. Expected to be <set>.`
- **The runtime mismatch** — only the shapes no static rule can see —
  moves to the shared expected/actual detail: an off-signature operand
  is named against `STRING, LIST or PATH`, an in-signature left names
  the right against the left's own kind (`PATH NOT NULL`, `STRING NOT
  NULL`, `LIST NOT NULL`).
- **`+` on paths** keeps its compile-time operand sentence (the `+`
  rule's entity row, `expected List<T> but was Path`); at runtime a
  path left with a non-list right answers the same expected/actual
  family naming `LIST`.
- **The plan-cache hit veto** gains a `||` classifier mirroring the
  rule over the pin model, so a template hit whose parameter values
  would flip the rule's verdict re-compiles instead of serving; a pair
  the mirror cannot judge takes the safe direction whenever a parameter
  rides it.

## Alternatives considered

- **Graduate the name only, keep the runtime-only typing.** Rejected:
  the reference answers the statically-knowable mismatches at compile
  time, and a wrong-typed parameter before the operator runs; shipping
  the name without the typing swaps a gate for a stage divergence.
- **Keep the row as an accepted no-op name.** Rejected:
  [ADR-0873](./0873-graduate-gql-stddev-spellings.md)'s own alternative
  — an opt-in that toggles nothing teaches a dead switch.
- **Judge parameters in the parameter-blind boolean-position walk.**
  Rejected: the parameter sentence needs the bound values, and a
  parameter-blind rule cannot produce it; the argument walk already
  holds both, and the hit veto re-derives through it.
- **Derive a `||` result type for non-constant operands so chains type
  statically.** Rejected: it touches the shared derived-type model and
  its plan-cache mirror for a corner (a chain whose left pair is
  decided) the per-node rows already answer soundly.

## Consequences

- A `relate.yaml` `preview:` list, a `RELATE_PREVIEW` value or a
  `--preview` flag naming `path-concatenation` now fails the open as an
  unknown feature, like any other unregistered name.
- `||` statements that the preview era answered at runtime now answer
  at compile time wherever an operand's kind is statically known; the
  error class stays the operator's `TypeError`.
- The scoped rule rides the plan-cache admission shape, so a cached
  `||` template re-compiles on hits whose parameters change an
  operand's kind — one wasted compile, never a served plan the fresh
  compile rejects.
- `path-construction` (ADR-0872) stays a listed preview row; the two
  features graduate separately, as [ADR-0637](./0637-path-construction-and-concatenation-preview.md)
  recorded.
