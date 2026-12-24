---
type: adr
area: cypher
claim: dcbc3a47ee734d2e0699101c66d246dcf06eeb16
date: 2026-12-24
deciders: Relate maintainers
name: 1043-search-window-constant-expression
status: accepted
tags:
  - dialect
  - errors
  - search
title: SEARCH window bounds follow the page-bounds constant-expression rule
REFERENCES:
  - "[[adr/0566-compile-time-static-rejections-are-syntax-errors]]"
  - "[[adr/0678-search-complex-patterns-and-entity-constrained-window]]"
---

# 1043: SEARCH window bounds follow the page-bounds constant-expression rule

## Context

A `SEARCH` clause's `SKIP` and `LIMIT` are page bounds — the same grammar
concept `RETURN` and `WITH` carry — but the two clause families were
validated by different rules. The projection shapes reject every variable
read in a bound through the constant-ness tier (`NonConstantExpression`,
the reference's 42N28); a parameter or a constant expression passes.
[ADR-0678](./0678-search-complex-patterns-and-entity-constrained-window.md)
gave the SEARCH window a bespoke, narrower rule instead: only a variable
the searching `MATCH` pattern itself newly binds was refused, under a
`SyntaxError` detail naming the pattern variable, while a name earlier
clauses already bound — a `WITH` import, a `VALUE` definition, an earlier
`MATCH` — was admitted into the window.

The narrower rule is a deviation, not a capability. The reference engine
refuses any variable in a page bound alike, and the admitted spellings
state a window that varies with the input row — a per-row paging the
projection shapes never allow, executing semantics the reference declines
to define.

## Decision

1. The SEARCH window slots — `LIMIT`, `SKIP`, per index source and on a
   combined source — delegate to the projection shapes' constant-ness
   tier, unchanged: any variable read (a pattern binding, an incoming
   name, the search binding itself) or graph pattern in the bound is the
   `NonConstantExpression` rejection, located at the bound; a parameter
   and a constant expression stay admitted.
2. The value-domain tier is not extended to SEARCH: a window bound's
   value domain keeps its existing runtime rule, the executor's
   non-negative INTEGER window evaluation.
3. The bespoke window rule is deleted together with its unlocated
   raise-site entry; the shared tier is the one spelling, so the
   ratchet shrinks.

## Alternatives considered

- **Keep the pattern-only rule.** Rejected: it admits a per-row window
  the reference refuses anywhere, raises a detail name the reference
  never raises, and leaves one grammar concept with two validators.
- **Apply both page-bounds tiers.** Rejected: the SEARCH window's value
  domain is already owned by the executor's window evaluation, and
  moving that domain fault to compile time changes a runtime class with
  its own corpus contract — a separate decision if it is wanted.
- **Reject at lowering instead of validation.** Rejected: the
  projection shapes reject at validation, and the SEARCH battery already
  walks the source tree per slot.

## Consequences

- Statements whose window reads an incoming name — previously accepted
  and executed per row — now fail at validation with the 42N28
  rejection; pattern-variable reads change kind and message from the
  bespoke `SyntaxError` detail to `NonConstantExpression`.
- The executor's per-row window evaluation stays as it is; only
  variable-reading bounds disappear, so parameters and constant
  expressions evaluate exactly as before.
- The reference syntax document states the rule beside the window
  semantics it already describes.
