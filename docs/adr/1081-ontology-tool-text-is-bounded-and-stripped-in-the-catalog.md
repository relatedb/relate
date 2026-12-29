---
type: adr
area: engine
claim: d757fba2b9d2a44da6dccc378c2b17135bade08c
date: 2026-12-29
deciders: Relate maintainers
name: 1081-ontology-tool-text-is-bounded-and-stripped-in-the-catalog
status: proposed
tags:
  - mcp
  - ontology
  - security
title: Ontology tool text is bounded and stripped of invisible characters where the catalog resolves it
REFERENCES:
  - "[[adr/0912-ontology-tools-catalog-and-mcp-exposure]]"
  - "[[adr/0227-ontology-document-format]]"
---

# ADR-1081: Ontology tool text is bounded and stripped of invisible characters where the catalog resolves it

## Context

[ADR-0912](./0912-ontology-tools-catalog-and-mcp-exposure.md) resolves the
`tools` an ontology document declares into one catalog that the Cypher
discovery procedures and the MCP surface both read. Tool **names** are
sanitised there (characters outside `[a-zA-Z0-9_-]` become `_`, 64
characters at most). The **text** an agent reads to decide how to use a
tool — the tool description, its title, and each parameter description — is
copied through unchanged: no length bound, and no handling of control,
bidirectional-override, zero-width or tag characters.

That text is written by whoever supplies the stored ontology: a document set
through `db.ontology.set` (including by an MCP client's own write call), a
store opened or pulled from elsewhere, or a markdown vault's committed
ontology file. The MCP server shows it to a model as tool documentation.
Characters a human reviewer cannot see, and text of unbounded size, make that
documentation a channel for instructions the reader of the document never
saw. Calls stay bounded by the statement gates, so the exposure is the model
being steered, not a wider permission.

## Decision

1. **One place.** The catalog extraction in `relate-ontology` normalises the
   tool description, title and every parameter description when it builds a
   resolved tool. MCP `tools/list`, `search_tools`, and the Cypher discovery
   procedures therefore show identical text; no surface re-implements it.
2. **Stripped characters.** Removed from those texts: C0 and C1 control
   characters except tab and newline (a lone carriage return becomes a
   newline), bidirectional embedding, override and isolate controls
   (U+202A–U+202E, U+2066–U+2069, and U+200E, U+200F, U+061C), zero-width and
   invisible formatters (U+200B–U+200D, U+2060–U+2064, U+FEFF, U+180E),
   and the Tag
   block (U+E0000–U+E007F).
3. **Bounds.** A tool description is at most 1024 Unicode scalar values, a
   title at most 128, a parameter description at most 512. A longer text is
   cut at the bound on a scalar-value boundary, and the cut ends with an
   ellipsis counted inside the bound.
4. **The stored document is unchanged.** `db.ontology.get` and the MCP
   `get_ontology` tool return the stored document byte for byte; only the
   resolved catalog text is normalised. A document that carries the stripped
   characters or exceeds a bound stays storable, as ADR-0912 requires of lint
   issues.
5. **A lint.** `db.ontology.set` raises a `WARNING` notification naming the
   tool and field when normalisation would change its text, through the lint
   channel ADR-0912 defines.
6. **No new flag.** The behaviour is always on; a store that relied on a
   longer or invisible-character description sees its resolved text change.

## Alternatives considered

- **Strip only on the MCP surface.** Rejected: the Cypher discovery procedures
  would show different text than MCP for the same tool, and every new surface
  would have to remember.
- **Reject such documents at `db.ontology.set`.** Rejected for the reason
  ADR-0912 gives: valid documents must stay storable.
- **Bounds from a document-wide size cap alone.** Rejected: a cap on the
  whole document does not bound one description, and a legitimate large
  document would force a loose cap.
- **Mark catalog text with a fixed origin prefix** so a model can tell
  documentation from its own instructions. Not decided here: it changes every
  description a client reads and needs its own look at the MCP wire shape;
  left as a follow-up option for the owner.

## Consequences

- A description over its bound, or one that contains a stripped character, is
  shown shorter or cleaned in `tools/list`, `search_tools` and discovery
  procedures. This is a behaviour change on a public surface for such
  documents only; ordinary descriptions are unchanged. The public API and wire
  shape of the surfaces do not change.
- The lint makes the change visible at the moment the document is stored.
- Tests plant U+202E, U+200B, a Tag-block run, a carriage return and a
  description past each bound, and check the stored document is unchanged.
