---
type: adr
area: cypher
claim: 97d231b41f1b282013e642bd2c18f21b24a39e48
date: 2026-12-28
deciders: Relate maintainers
name: 1068-closed-conjuncts-judge-statement-pinned-clock-reads
status: accepted
tags:
  - dialect
  - errors
  - semantics
title: A closed WHERE conjunct judges a temporal constructor — its clock reads are pinned per statement
REFERENCES:
  - "[[adr/0895-closed-where-conjuncts-fail-when-the-filter-starts]]"
---

# ADR-1068: A closed WHERE conjunct judges a temporal constructor — its clock reads are pinned per statement

## Context

[ADR-0895](./0895-closed-where-conjuncts-fail-when-the-filter-starts.md)
judges the closed conjuncts of a `WHERE` when the filter that owns them
starts, and defines closed as naming "no variable, no aggregate, no
subquery and no non-deterministic function". Its own probe table names
the temporal constructors — the reference raises
`WHERE datetime({timezone:'Nope/Zone'}) IS NOT NULL` (22000) where
Relate answered `[]` — but the implementation mapped "non-deterministic
function" onto the executor's conservative row-stability classification,
which declines every temporal-constructor spelling: the plain spellings
(`date`, `datetime`, `localtime`, `localdatetime`, `time`, the GQL
aliases) carry the registry's nondeterministic row flag, and the
`<kind>.<mode>` and `<kind>.truncate` spellings derive volatility from
their clock-sampling implementation shape. So an invalid constant
temporal constructor in a `WHERE` no row reaches —
`date({year: 2015, month: 2, day: 30})`,
`localdatetime({date: null, hour: 12})`,
`datetime({year: 2024, month: 13})` — answered `[]` while the same
expression with a row raises, and while `1999 / 0` in the same position
already raises. The one-argument string form was never affected: the
planner constructs a static string argument at compile time and rejects
the literal that cannot construct there.

Two different questions were conflated. Row stability — may a call be
hoisted out of per-row evaluation? — is deliberately conservative: the
classification is name-based, cannot see the argument, and treats a
false positive as "no fast path". Statement volatility — can two
evaluations inside one statement answer differently? — has its own
canonical row in core (`is_statement_volatile`): the entropy samplers
(`rand`, `randomUUID`, `uuid`), the realtime millis clock (`timestamp`),
and the `.realtime` clock spellings. Everything else a temporal
constructor does is fixed within the statement: every statement entry
installs `QueryClockGuard`, which pins the instant the no-argument and
timezone-only forms read, and a component map, a string, an epoch map or
a `(value, pattern)` pair never reads the clock at all. The `.statement`
and `.transaction` spellings name that pin; `<kind>.truncate`'s
one-argument form truncates the pinned current value.

## Decision

1. ADR-0895's "non-deterministic function" is the statement-volatile
   set, not the row-stability set: a conjunct naming no variable, no
   aggregate, no scope-bearing form, no statement-volatile call and no
   row-state call (`file()`, `linenumber()`, which read the `LOAD CSV`
   row's own position rather than their arguments) is closed and judged
   when its filter starts. A temporal constructor is judged in every
   spelling except `.realtime`: its clock reads are pinned per
   statement, so the judgment at filter start sees the same value — or
   the same error — a row would.
2. The row-stability classification is unchanged: the hoisting paths
   (seek bounds, the `CALL { … }` fast path, the aggregate-site and
   index-search evaluate-early proofs) keep declining every
   temporal-constructor spelling, exactly as before. No fast path
   widens.
3. The error is the statement's own: the judged constructor raises the
   class, text and status pair the same expression already raises with
   a row — the invalid component map (`invalid date`), the null source
   key (`Cannot construct date from: NO_VALUE`), the unknown timezone
   (`unknown timezone '…'`). No new error text, and no plan-time
   rejection: the field-map and `(value, pattern)` forms keep their
   runtime classes, which the language corpus pins.
4. Nothing is cached across statements by the judgment: it evaluates at
   filter start, inside the statement's own clock pin, once per
   execution — the template-keyed plan cache still shares one plan
   across executions and parameter values, and the front end's literal
   fold keeps refusing the clock-reading map form (a folded value would
   be a lowering-time instant baked into the plan). A statement-volatile
   conjunct (`rand()`, `date.realtime()`, `timestamp()`) and a row-state
   call keep lazy evaluation.

## Consequences

- The temporal row of ADR-0895's probe table is delivered: statements
  the reference rejects at filter start now raise without a row, in
  every spelling whose clock the statement pins — the plain spellings,
  `.statement`, `.transaction` and `<kind>.truncate`.
- The judge's classification lives beside the row-stability one in the
  builtin registry (`is_statement_unstable_node` beside
  `is_row_unstable_node`), reading core's one statement-volatile row and
  the registry's row-state flag — no second copy of either table.
- A conjunct that evaluates to `false` (a valid constructor under
  `IS NULL`) still decides the conjunction as ADR-0895 rules; a
  statement-pinned clock reading evaluated at filter start is the same
  reading a row sees, so no verdict changes.
- Known remaining divergence, carried from ADR-0895: where the reference
  proves a source empty, no filter starts there and nothing raises; and
  the `.realtime` spellings stay outside the judgment (per-call
  volatile, as the reference's own nondeterministic-function rule has
  them).

## Alternatives considered

- **Narrow the registry's row flag so temporal constructors count as
  row-stable everywhere.** Rejected: it widens every hoisting fast path
  in the same change, and the conservative row-stability answer is a
  documented design (a false positive is "no fast path", never an
  error) this decision has no reason to revisit.
- **Judge only the spellings the reference was probed on (the plain
  constructors).** Rejected: the reference's own behavior — it judges
  the clock-reading `datetime({timezone: …})` at filter start — is the
  statement-pinned principle, and `.statement`/`.transaction`/truncate
  are the same class by that principle; splitting the spellings would
  re-introduce an unprincipled boundary inside one rule.
- **Reject the invalid map form at plan time, as the string form is.**
  Rejected: the field-map and `(value, pattern)` forms' runtime classes
  are pinned by the language corpus; ADR-0895's judgment point (filter
  start, per execution, per parameter value) is the contract that keeps
  them.
