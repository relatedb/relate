---
type: adr
area: engine
claim: defb2bce1ad6bc550fc4fc8b3fa95bd1b89f1ef8
date: 2026-12-21
deciders: Relate maintainers
name: 0993-grouping-is-a-typed-ir-fact
status: proposed
tags:
  - planner
title: Grouping is a typed IR fact — GroupBy::Infer vs GroupBy::Explicit, never a three-state Option
REFERENCES:
  - "[[adr/0198-collect-list-concat]]"
  - "[[adr/0921-clause-spans-write-before-call-in-transactions]]"
---

# ADR-0993: Grouping is a typed IR fact — `GroupBy::Infer` vs `GroupBy::Explicit`, never a three-state Option

## Context

The parser's syntax tree types the `GROUP BY` clause: an explicit key list,
the explicit empty grouping set `GROUP BY ()`, and `GROUP BY ALL` are
distinct variants. Lowering into the planner IR flattens that fact:
`Clause::With` and `Clause::Return` in relate-ir carry
`group_by: Option<Vec<Expr>>`, where a doc comment encodes three states —
`None` means "no `GROUP BY` clause; infer the keys from the
non-aggregating items" (the inference [ADR-0198](./0198-collect-list-concat.md)
pins), `Some(vec![])` means the explicit empty grouping set (one global
group), and `Some(keys)` means explicit keys. The borrowed projection-slot
view over the two clauses carries the same `Option`.

The distinction is semantic: inferring keys and grouping by the empty set
give different answers for the same projection, so a reader that mistakes
one state for the other silently changes a query's result. Today every
reader re-derives the distinction from the `Option` shape — roughly 150
non-test references across relate-front, relate-planner, relate-ir and
relate-executor — and every rewrite building a synthetic `WITH` or `RETURN`
picks a state by writing a bare literal. A literal that writes `None` where
the source clause was explicit-empty, or vice versa, compiles and changes
semantics; nothing in the type stops it. An invariant carried by a comment
and re-read by shape is the encoding the code-shape rules exist to prevent.

## Decision

1. **A typed `GroupBy` in relate-ir.** relate-ir gains a public `GroupBy`
   enum with two variants: `Infer` (no `GROUP BY` clause; keys inferred
   from the non-aggregating items) and `Explicit(Vec<Expr>)` (the clause's
   own keys; the empty vector is the explicit empty grouping set).
   `Clause::With`, `Clause::Return` and the projection-slot view carry
   `GroupBy` instead of `Option<Vec<Expr>>`.
2. **Lowering maps, never re-encodes.** relate-front's lowering maps the
   parser's typed clause one-to-one: no clause → `Infer`, an explicit key
   list → `Explicit(keys)`, `GROUP BY ()` → `Explicit(vec![])`, and
   `GROUP BY ALL` → `Explicit` of the resolved non-aggregating partition,
   as today.
3. **Readers match the variant.** Every consumer — validation, aggregate
   planning, ORDER BY strategy, the walk and the projection-slot readers —
   matches `Infer` vs `Explicit` instead of inspecting an `Option`; a
   rewrite constructing a synthetic projection clause names the state it
   means.
4. **No behavior change.** Query semantics, plans, errors and result
   shapes are identical before and after; the change is the type, its
   construction sites and its readers.

## Alternatives considered

- **Do nothing — keep the comment-documented `Option`.** Rejected: each
  new reader must re-learn the comment, and each synthetic-clause
  constructor can silently pick the wrong state.
- **Three variants — `Infer`, `ExplicitEmpty`, `ExplicitKeys`.** Rejected:
  zero keys is a legitimate explicit value, not a third state; once
  `Infer` is named, `Explicit(vec![])` is unambiguous, and a third variant
  adds match arms with no distinct semantics anywhere downstream.
- **Keep the `Option`, add helper predicates or a newtype.** Rejected:
  predicates beside an `Option` leave every illegal read representable and
  split the fact between the field and the helpers.
- **Type it in relate-front only, leave the IR.** Rejected: the IR is the
  contract the planner and executor read; typing one side of the lowering
  boundary keeps the lossy encoding on the side with the most readers.

## Consequences

- relate-ir, relate-front and relate-planner are published crates at the
  workspace version; changing the field type of the public `Clause`
  variants is a breaking change for those crates and rides the next
  workspace release. The public `relate` API (`relate::Database`) is
  unchanged, and no client surface, spec or example is affected.
- The migration is one mechanical sweep: the field, its lowering, the
  projection-slot view and every reader and test constructor move in a
  single change; test impact is constructor literals and pattern matches,
  not expectations.
- No performance or memory effect: the enum occupies the same
  niche-optimized layout as `Option<Vec<Expr>>`, and no allocation or
  traversal changes.
- Precedent: carrying a typed fact across the relate-ir boundary follows
  [ADR-0921](./0921-clause-spans-write-before-call-in-transactions.md),
  which moved clause spans into the same types.
