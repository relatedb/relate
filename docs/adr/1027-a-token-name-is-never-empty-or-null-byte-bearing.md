---
type: adr
area: cypher
claim: f4625681759a7fc4acfdf76a9a40c8d25fdbf178
date: 2026-12-23
deciders: Relate maintainers
name: 1027-a-token-name-is-never-empty-or-null-byte-bearing
status: accepted
tags:
  - semantics
  - errors
title: A label, relationship type or property key is never empty or null-byte-bearing; the write is refused where the name is read
REFERENCES:
  - "[[adr/0182-unicode-identifiers]]"
---

# ADR-1027: A label, relationship type or property key is never empty or null-byte-bearing; the write is refused where the name is read

## Context

An empty token name is accepted today wherever a name is written in the query text:
``CREATE (:``)``, ``CREATE ()-[:``]->()``, ``CREATE ({``: 1})``, ``SET n:``` ``,
``SET n.`` = 1``, ``MERGE (:``)``, ``REMOVE n:```, the indexes and constraints that
name a label or key, and every property key of a map that reaches a write as a
value: ``SET n += $m``, ``SET n = $m``, ``CREATE (n $m)``, ``MERGE (n $m)``.
An accepted empty token is a name no later statement can spell without
backticks, the source of an internal-invariant failure in a graph type, and a
dump that replays differently.

Neo4j 2026.09 refuses an empty (or null-byte-bearing) token name everywhere a
label, relationship type or property key is named — in `CREATE`, `MERGE`,
`SET`, `REMOVE`, `MATCH`, `WHERE`, `RETURN`, `ORDER BY`, label expressions,
map-projection selectors (`n {.``}`), index and constraint definitions and the
`db.create*` procedures — with `'' is not a valid token name. Token names
cannot be empty or contain any null-bytes.` at the name's position (GQLSTATUS
42I11). It does not refuse them where no token is made: a map literal key
(`{``: 1}`), a variable or alias (``AS ```), a dynamic property read
(`n[$k]`), or `keys()` over a map.

Three things already refuse it: a dynamic label or property key (`SET
n:$($l)`, `SET n[$k] = 1`, 42I11 `invalid name. A label name cannot be empty or
contain any null-bytes`), the graph-type body (`'' is not a valid token name`),
and the predicate behind both (`relate_core::is_valid_token_name`). The rest
read the name and accept it.

## Decision

**A label, relationship type or property key is valid only when
`relate_core::is_valid_token_name` holds. A name that fails it is refused
before it can be written, with a syntax error (42I11) in Neo4j's wording and,
for a name in the query text, at the name's position.** The rule is checked
at exactly two places, so there is one predicate and no per-site copy:

1. **The parser, for a name written in the query text.** The one reader of a
   label or relationship-type name and the property-key readers (property
   access, inline pattern maps, `SET`/`REMOVE` items, map-projection
   selectors, index and constraint property lists) check the name as they
   read it. This covers every statement shape, reads included, as Neo4j does,
   and costs nothing per execution: the check runs once at parse and a cached
   plan never repeats it.
2. **The one property-map admission walk, for a key that arrives as a value**
   (`admit_props`: `SET =`, `SET +=`, `CREATE`/`MERGE` with a map parameter or
   expression). A bound map's keys are the only token names the parser cannot
   see; the check is one `is_empty` and one NUL scan per key, on maps that
   already pay a per-key admission.

The message of both is `42I11: '<name>' is not a valid token name. Token names
cannot be empty or contain any null-bytes.` Every rendering of the refusal —
the parser's, the admission walk's and the graph-type body's, which gains the
leading status — comes from one helper in `relate_core`. The dynamic positions
keep their existing 42I11 text, which is Neo4j's own GQL status description
for the same failure: the two spellings are Neo4j's, and the dynamic message
does not change.

What is **not** refused: a map literal key, a map value read, `keys()`,
variables, aliases and a dynamic property read (`n[$k]`), because none of them
creates or names a token. **Opening a store, replaying the WAL and loading a
checkpoint never refuse an existing empty token**: the rule guards admission
of a new write, not recovery, so a store written before this decision opens
and its data stays reachable through the dynamic forms.

## Alternatives considered

- **Check in the catalog interner.** One site, but it runs per write on the hot
  path, runs after planning (the error loses its position), and the interner
  is infallible by design. Rejected: it adds cost to every token lookup to
  catch what the parser and one map walk catch at no steady-state cost.
- **Refuse only writes.** Matches the ticket's title, not Neo4j: ``MATCH
  (n:``)`` would still parse, and the parser would need to know the clause
  kind at every name. Rejected: refusing at the name is simpler and is what
  Neo4j does.
- **Also change the dynamic message to the token-name spelling.** Rejected:
  Neo4j keeps both spellings for the same status, and changing the existing
  one is a needless break of a documented error text.

## Consequences

- A statement that names an empty label, relationship type or property key
  now fails to parse, where it ran before. A script or dump that carried one
  must be changed. This is the documented behaviour change; `docs/api/*/spec.md`
  for the CLI, Rust, Bolt, HTTP and MCP surfaces name the rule once, and every
  surface reports the same syntax error because the check lives in the engine,
  not a surface.
- An existing store that already holds an empty token stays openable and
  readable, but `n.`` ` and `:`` ` can no longer be written in a query;
  `n[$k]` with `$k = ''` reads the property. A `SET n = <entity>` or
  `SET n += <entity>` copy that carries such a key is refused like any map
  carrying one.
- No storage, WAL-format or memory change; no added per-execution cost beyond
  the per-key check on bound maps.
- The shared hostile-name test corpus keeps every name; the round trips that
  write a name into a token position run over the names a token can carry,
  and each refused name is pinned refused where it is written.
- The spec harness: the only rows that spell an empty name are the openCypher
  TCK `Boolean4` and `NOTLogicalOperations` map-literal keys (`{``: null}`),
  which stay accepted. No row pins acceptance of an empty label,
  relationship type or property key.
