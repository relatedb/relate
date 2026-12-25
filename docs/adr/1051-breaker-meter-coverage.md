---
type: adr
area: engine
claim: a64ba3ee7aad5c37a70717efe91a17ba8ebc2155
date: 2026-12-25
deciders: Relate maintainers
name: 1051-breaker-meter-coverage
status: accepted
tags:
  - memory
  - testing
  - executor
title: A declared breaker's meter must grow with its real retained peak
REFERENCES:
  - "[[adr/0463-expression-allocation-budget]]"
  - "[[adr/0555-operators-stream-rows-never-accumulate]]"
  - "[[adr/0871-profile-peak-working-set-per-operator-and-statement]]"
  - "[[adr/0969-every-statement-runs-under-a-retained-memory-meter]]"
  - "[[adr/0995-bug-corpus-reinjection]]"
---

# 1051: A declared breaker's meter must grow with its real retained peak

## Context

[ADR-0969](./0969-every-statement-runs-under-a-retained-memory-meter.md)
point 4 says a breaker's meter "must track its real peak", and the meter
oracle (`relate/relate/tests/meter_oracle/`) measures both. It does not
assert it: `flatness::violations` gives a declared breaker no verdict ("a
breaker has no verdict: it may grow"), so a breaker may retain without
charging and every check stays green. The bug corpus
([ADR-0995](./0995-bug-corpus-reinjection.md)) has the case: the fused map
of a `COMBINE` was held outside the workspace pool. With that bug on, the
meter of a two-source `COMBINE` reads 848 B at 2,000, 8,000, 16,000 and
32,000 documents while the real peak grows from 2.1 MB to 33.9 MB, and the
oracle passes.

No existing case is a `COMBINE`, and a measurement of the 27 declared
breakers on main shows the rule is not vacuous: four of them already
retain without charging in proportion (table below). Raw byte coverage
(meter growth over real growth) cannot be the rule: the allocator counts
requested bytes and the meter a logical model, so honest breakers sit
anywhere between 0.03 (`COMBINE`) and 1.5 (a full sort). What an honest
meter does is grow in proportion.

## Decision

1. **The metric.** For a declared breaker run at row counts `n0 < n1`
   (the oracle's 2,000 and 32,000), with `real` the net allocator peak (the
   plain run's live-byte high-water minus the `RETURN 1` baseline) and
   `meter` the statement ledger's peak, from the `PROFILE` run:

   `rel = (Δmeter ÷ max(meter0, F)) ÷ (Δreal ÷ real0)`

   with `Δmeter = meter1 − meter0`, `Δreal = real1 − real0`, and `F` the
   oracle's existing 64 KiB flatness slack. `real` is the counting
   allocator's peak on one query thread, as the oracle already measures it.
   RSS is out: it is not repeatable (ADR-0969 point 3).
2. **The rule.** A declared breaker whose real peak grew by at least 3x
   across the two row counts must have `rel >= 0.5`. Below 3x the case is
   not judged: near-flat cases would be decided on allocator noise, and a
   case that fails the precondition is reported by name, never silently
   skipped.
3. **Why the floor `F`.** A meter that starts tiny makes `Δmeter ÷ meter0`
   numerically fragile (the two list expressions start at 104 B). The floor
   turns it into a growth measured against 64 KiB for such cases, so a
   meter that moves by a few bytes is judged a miss and not a large ratio.
   No honest breaker starts below the floor except the cases that already
   miss, so the floor changes no verdict on the measured corpus. A second
   form, the exponent `ln(meter1 ÷ meter0) ÷ ln(real1 ÷ real0)`, agrees:
   0.91 or more for every honest breaker, 0 or below for the misses.
4. **The threshold.** `0.5`, taken from the measurement: the lowest honest
   breakers are `Distinct` at 0.76 and `SetProperty` at 0.82; the misses are
   at or below 0.00. The margin on both sides is wide.
5. **Noise.** Two runs of main differ in 15 of 148 cells. Real peaks differ
   by at most 0.2%. One meter cell is not repeatable: `UnionDistinct` at
   32,000 rows read 9,382,822 B in one run and 8,371,960 B in another (11%).
   That moves its `rel` from 1.20 to 1.35, far from 0.5, so the rule is a
   threshold with margin and never an equality. The oracle's single query
   thread and fixed fixtures stay the only source of real figures.
6. **A shrink-only list.** Breakers that miss the rule today are named in a
   list in the oracle, each with its ticket in the list file (the
   convention of the existing `KNOWN_NOT_FLAT` list). The list only shrinks:
   a listed breaker that now meets the rule fails until its entry is
   removed; an unlisted breaker that misses fails; adding an entry is a
   regression and a reviewer rejects it. A listed entry is an under-charge
   defect (ADR-0463, ADR-0555), so each has its own ticket. The list
   starts with four cases: `ShortestPath`, `IndexBuild`, `ListComprehension`
   and `ReduceList`.
7. **`COMBINE` joins the corpus** as a declared breaker: a preview store
   with two fulltext indexes over the same documents, a `COMBINE` of both,
   at the oracle's four row counts.
8. **Failure messages** name the case, `rel`, both real and both meter
   figures, the rule and the fix (charge the retained structure through the
   workspace ledger) or the escalation (an entry needs a ticket and a
   reviewer's agreement).

## Measured on main

`rel` at 2,000 to 32,000 rows, ascending: `ShortestPath` −0.07 (its meter
falls from 192,546 B to 546 B while the real peak grows 15.7x),
`IndexBuild` 0.00, `ListComprehension` 0.00, `ReduceList` 0.00,
`Distinct` 0.76, `SetProperty` 0.82, then 0.99 to 2.13 for the other 21
breakers including `COMBINE` at 1.00. The lowest real growth among them is
4.3x (`InTransactions`), above the 3x precondition.

## Consequences

- A breaker that retains without charging is red in the oracle, whatever
  its operator, and the bug-corpus case that motivated this is caught.
- The oracle gains one case and one assertion; no engine code changes in
  the decision's own PR, and the four listed defects are fixed in their own
  changes, each shrinking the list.
- A breaker added without a case still fails to compile (exhaustive
  classification, unchanged).
- The rule extends the meter oracle as it stands on main (the `PROFILE`
  statement peak of ADR-0871 against the counting allocator) and does not
  depend on ADR-0969 being accepted; it is the assertion that ADR-0969
  point 4 asks for, and stands if that ADR changes.
- The rule reads relative growth, so a charge that is a fixed multiple of
  the real bytes, however small, passes: the rule detects a missing charge,
  not a wrong constant, which the per-operator `m/net` column still shows.

## Alternatives

- **Raw byte coverage** (`Δmeter ÷ Δreal`): rejected, honest breakers span
  0.03 to 1.5 because of the unit model.
- **RSS for the real peak**: rejected, not repeatable.
- **Assert breakers equal their real peak within a factor**: rejected for
  the same unit-model reason, and it would refuse constant-factor model
  changes that are not defects.
