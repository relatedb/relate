---
type: adr
area: engine
claim: 5bdc08375277208bdaf692f9ed2370b090c2a490
name: 1059-names-a-statement-writes-are-not-unknown-name-evidence
status: accepted
tags:
  - mcp
  - observability
  - result-metadata
title: Names a statement writes are not unknown-name evidence for its later reads
REFERENCES:
  - "[[adr/0363-query-notifications]]"
  - "[[adr/0773-classify-statement-as-sent-for-access-gates]]"
  - "[[adr/1054-one-scenario-set-runs-on-every-surface-and-is-compared-with-the-rust-api]]"
---

# ADR-1059: Names a statement writes are not unknown-name evidence for its later reads

## Context

[ADR-0363](./0363-query-notifications.md) derives `UnknownLabelWarning`
(`01N50`), `UnknownRelationshipTypeWarning` (`01N51`) and
`UnknownPropertyKeyWarning` (`01N52`) from read-side evidence only: a
`CREATE`/`MERGE` target pattern and a `SET`/`REMOVE` target contribute
nothing (decision 13), because a fresh store would otherwise warn that
`Person` and `name` do not exist about the statement's own output.

That rule stops at the write clause. A read clause of the same statement that
uses the name the write just created still counts as evidence against a
catalog that has not seen the write yet:

```cypher
CREATE (n:Parity {name: 'a'}) RETURN n.name AS name
```

reports `01N52` for `name` in `EXPLAIN`, in `PROFILE` and in the
classification the MCP cypher tools return (decision 10), while a plain run on
the Rust API, the C ABI and HTTP reports an empty list. The warning is false
in the way decision 13 set out to prevent: the key exists the moment the
statement's write clause has run, and the advice "check the spelling" is aimed
at a name the statement spelt itself.

The cross-surface parity gate ([ADR-1054](./1054-one-scenario-set-runs-on-every-surface-and-is-compared-with-the-rust-api.md))
compares each surface's notification list with the Rust API's and found this
as the one scenario on which MCP differs.

## Decision

1. **The statement's own writes are recorded in statement order.** While the
   statement-scoped kinds are derived, the labels, relationship types and
   property keys a clause writes are collected with their position in the
   statement's clause walk: the labels, types and pattern property-map keys of
   a `CREATE` or `MERGE` target pattern, a `SET n.key = …` target key, the
   literal keys of a `SET n = {…}` or `SET n += {…}` map (a parameter or
   computed map names no static key), and the labels of a `SET n:Label`,
   including those under `MERGE … ON CREATE` and `ON MATCH`.
2. **A read after a write of the same name raises no unknown-name warning.**
   A read of a label, relationship type or property key whose first mention
   in the statement comes after that name was written by the same statement
   is the statement's own output and is skipped, for `01N50`, `01N51` and
   `01N52` alike.
3. **A read before the write, or with no write, still warns.** `MATCH
   (n:Ahead) CREATE (:Ahead)` reads `Ahead` from the stored catalog before the
   `CREATE` runs, so it warns. A misspelt read that nothing in the statement
   writes (`CREATE (n:Parity {name: 'a'}) RETURN n.nmae`) warns exactly as
   before.
4. **The three table rows read:**

   | Kind | Code | Raised when |
   | --- | --- | --- |
   | `UnknownLabelWarning` | `01N50` | A **read** node pattern names a label absent from the catalog and the statement has not written that label earlier. |
   | `UnknownRelationshipTypeWarning` | `01N51` | A **read** relationship pattern names a type absent from the catalog and the statement has not written that type earlier. |
   | `UnknownPropertyKeyWarning` | `01N52` | A **read** pattern property predicate or read property access names a key absent from the view's interner (a superset of `db.propertyKeys`' stored-key walk, including an explicit transaction's scratch writes) and the statement has not written that key earlier. |

   Severity, category, the remedy text and the rest of decisions 5 and 13
   stand; this ADR only narrows when the three kinds fire.
5. **Nothing else changes.** The rule lives in the one statement-scoped
   derivation, so `EXPLAIN`, `PROFILE` and the MCP classification move
   together; a plain run still builds no tree and reports its empty list
   ([ADR-0363](./0363-query-notifications.md) decision 3), and the MCP tools
   keep returning the classification's list (decision 10).

## Alternatives considered

- **Align MCP with the plain-run list.** It makes MCP equal the other
  surfaces for every statement, but it reverses decision 10 and drops every
  plan-time hint the cypher tools give an agent before it runs a statement
  (cartesian products, unknown names in a read, deprecations). Rejected: the
  documented MCP behaviour is useful; only the false warning is wrong.
- **Subtract every written name from every read, wherever it sits.** Simpler,
  but `MATCH (n:Ahead) CREATE (:Ahead)` would then hide a real typo in the
  read. Rejected: scope is a property of the clause's position, as decision 13
  already argued.
- **Track the entity a key was written on.** Precise for `n.name` after
  `CREATE (n {name: …})`, but it needs binding analysis the notification pass
  does not otherwise carry, for a diagnostic that is advisory. Rejected: the
  per-name, per-statement rule has the one-sided guarantee the diagnostic
  needs (it may stay silent about a typo another clause also writes, never
  warn about a name the statement created).
- **Leave it and record a known divergence.** Keeps a false warning on the
  surface agents read most. Rejected.

## Consequences

- `EXPLAIN` and `PROFILE` of a write that later reads a label, relationship
  type or key it wrote earlier lose the `01N50`/`01N51`/`01N52` entry they
  carried; the MCP `read_cypher`/`write_cypher` envelope's `notifications`
  list follows. Other surfaces' plain-run lists are unchanged (still empty).
- A misspelling that the same statement also writes is no longer reported
  (a false negative, on the safe side).
- The Rust and MCP specs and the MCP stdio example state the rule in the same
  change, and the parity gate's known-divergence entry for the scenario is
  removed.
- [ADR-0363](./0363-query-notifications.md) gains a later-references note;
  its other decisions stand.
