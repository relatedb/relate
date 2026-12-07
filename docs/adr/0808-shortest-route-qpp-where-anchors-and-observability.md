---
type: adr
area: engine
claim: 7a3fc59ac8ce5dafdc81dfbdd4ce2ed2e326f8d5
date: 2026-12-07
deciders: Relate maintainers
name: 0808-shortest-route-qpp-where-anchors-and-observability
status: accepted
tags:
  - executor
  - observability
  - pattern-matching
  - perf
title: 1-hop QPP WHERE decomposition, Fan/Loop anchors, and shortest-route PROFILE observability
REFERENCES:
  - "[[adr/0186-match-clause-shortest-path-bfs]]"
  - "[[adr/0538-traversal-rung-observability]]"
  - "[[adr/0568-shortest-selectors-as-physical-operators]]"
  - "[[adr/0720-flat-bytecode-node-predicate-evaluator]]"
  - "[[adr/0754-quantified-predicate-reads-later-singleton-final-binding]]"
  - "[[adr/0776-shortest-route-relationship-predicates]]"
---

# ADR-0808: 1-hop QPP WHERE decomposition, Fan/Loop anchors, and shortest-route PROFILE observability

## Context

The shortest-path route ([ADR-0186](./0186-match-clause-shortest-path-bfs.md))
answers routed selector patterns by breadth-first search and was widened to
carry relationship predicates in
[ADR-0776](./0776-shortest-route-relationship-predicates.md). Two syntactic
cliffs remained for 1-hop quantified path patterns (QPPs):

- Any group-level `WHERE` clause (`((x)-[r]->(y) WHERE …)+`) declined the
  route to enumerate-then-select, even when equivalent to element-inline
  predicates.
- 1-hop QPPs were restricted to bounded pair anchors, declining one-to-many
  fans (unanchored targets) and same-node loops. On cyclic graphs of even a
  few dozen nodes, falling back to trail enumeration hangs exponentially.

In addition, traversal-rung observability
([ADR-0538](./0538-traversal-rung-observability.md)) had no distinct rung for
`shortest_route`: both the BFS route and the enumeration fallback reported
`walker`, leaving silent declines invisible to `PROFILE` plan-shape tests.

## Decision

1. **Decompose 1-hop QPP group `WHERE` conjuncts.** Top-level `AND` conjuncts
   over local elements and already-bound names are partitioned once at route
   admission (deferred references to later singletons keep
   [ADR-0754](./0754-quantified-predicate-reads-later-singleton-final-binding.md)'s
   walker fallback):
   - Head-only and tail-only conjuncts fold into the corresponding inner
     boundary node and compile to `NodeBytecode`
     ([ADR-0720](./0720-flat-bytecode-node-predicate-evaluator.md)) alongside
     element-inline node predicates.
   - Relationship-only conjuncts fold into per-relationship `RelAdmission`
     ([ADR-0776](./0776-shortest-route-relationship-predicates.md)).
   - Zero-local-variable conjuncts evaluate lazily on the first traversed hop
     so zero-length (`min = 0`) matches survive while `L >= 1` trails
     short-circuit.
   - Cross-element conjuncts (referencing multiple local elements, including
     `OR`/`NOT` across head, relationship, and tail) compile into a
     direction-aware per-step admission (`StepAdmission`) checked in the shared
     hop reader via the general evaluator, orienting `(from, rel, to)` in the
     pattern's forward direction even during reversed or undirected searches.
   The pair reach cache keys on relationship, step, and interior admission
   row-invariance so parameter-only predicates stay reusable across rows while
   row-dependent predicates isolate per route.
2. **Admit Fan and Loop anchors for 1-hop QPPs.** Lift the pair-only gate so
   1-hop QPPs use `Pair`, `Fan`, and `Loop` anchors. Layered expansion
   separates reached nodes (candidate targets reported per layer) from
   expandable interior nodes, enforcing head and tail boundary checks on fan
   origins and targets while preserving depth-0 self-pairs when `min = 0`.
   Batched multi-source sweep is bypassed whenever interior or step admissions
   are active.
3. **Expose `KernelRung::ShortestRoute`.** Extend
   [ADR-0538](./0538-traversal-rung-observability.md)'s `KernelRung`
   vocabulary with `ShortestRoute` (wire name `shortest-route`), recorded per
   `MATCH` clause when `shortest_route` serves the clause without falling back
   to the walker, and carried through the shared wire, formatter, and surface
   specs.

Executor gate: (a) no composable physical operator (`Scan`,
`Filter`/`NodeBytecode`, `Expand`, `ExpandInto`, `HashJoin`, `SemiMasker`,
`Aggregate`) expresses shortest-path selection without enumerating trails —
the shortest-path engine is the existing physical operator for the selector
family ([ADR-0568](./0568-shortest-selectors-as-physical-operators.md));
(b) no new executor rung is added or retired — this lifts QPP `WHERE` and
Fan/Loop declines from `shortest_route` (shrinking enumeration fallback) and
names that existing rung in `KernelRung`; (c) single-node conjuncts compile
to `NodeBytecode`
([ADR-0720](./0720-flat-bytecode-node-predicate-evaluator.md)) while
relationship and cross-element conjuncts use the canonical general evaluator
([ADR-0776](./0776-shortest-route-relationship-predicates.md)) with no new
predicate subset; (d) differential parity against the forced walker and
`PROFILE` plan-shape assertions pin plain variable-length, parenthesized
1-hop QPP, inline `WHERE`, group `WHERE` (single-node, relationship,
cross-element, `OR`/`NOT`, 3VL/constant, `$param`), reversed/undirected hops,
`min = 0`/`min = 1`, and Pair/Fan/Loop anchors onto `shortest-route` with
bounded expansion on cyclic graphs.

## Alternatives considered

- **Send all QPP `WHERE` conjuncts to `StepAdmission` without decomposition.**
  Rejected: single-node predicates would lose `NodeBytecode` compilation and
  vertex-level interior pruning, leaving a cliff between inline and group
  `WHERE`.
- **Add a multi-element bytecode compiler.** Rejected: violates the
  one-evaluator rule
  ([ADR-0720](./0720-flat-bytecode-node-predicate-evaluator.md)); cross-element
  predicates run inside the bounded BFS hop reader via the general evaluator.
- **Keep 1-hop QPPs pair-only and raise the seek-pair limit.** Rejected:
  unanchored targets on modest graphs still exceed any fixed cap and hang in
  trail enumeration.
- **Keep reporting `walker` for `shortest_route` in `PROFILE`.** Rejected:
  leaves silent declines invisible in production builds and prevents `PROFILE`
  plan-shape assertions from distinguishing BFS from enumeration.

## Consequences

- 1-hop shortest-path syntactic perturbations (plain variable-length, QPP,
  inline or group `WHERE`, unanchored targets, loops) run in polynomial
  BFS/class-walk time rather than enumerating trails.
- `PROFILE` distinguishes `shortest-route` from `walker` across all surfaces,
  exposing route declines immediately.
- Multi-hop QPP bodies, `min > 1`, and deferred later-singleton references
  ([ADR-0754](./0754-quantified-predicate-reads-later-singleton-final-binding.md))
  stay on the walker with unchanged semantics.
- Later references are added to
  [ADR-0186](./0186-match-clause-shortest-path-bfs.md),
  [ADR-0538](./0538-traversal-rung-observability.md), and
  [ADR-0776](./0776-shortest-route-relationship-predicates.md).
