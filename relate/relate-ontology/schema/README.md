# Vendored Ontology Graph Spec files

Pinned from the published crate `ontology-graph-spec 3.1.0` (upstream
commit `ebbf589b997c2ce049f37b51ab7b672406345268`, the crate's recorded
VCS revision). The pin is replaced in place by each released version
(ADR-0874 for 2.0.0; the 3.1.0 bump is its own ADR), and the crate's
embedded schema is the executed artifact (ADR-0744 §4).

- `ontology-graph-spec.schema.json` — the JSON Schema (2020-12) for the
  published Ontology Graph Spec 3.1.0, byte-identical to the schema the
  `ontology-graph-spec 3.1.0` crate embeds. The delta against the 2.0.0
  pin is the removed property types `LIST<ANY>`, `FLOAT32`,
  `LIST<FLOAT32>`, `INTEGER8`/`INTEGER16`/`INTEGER32` and their list
  forms, the added `LIST<UUID>` (the closed `Neo4jType` vocabulary goes
  from 39 to 31 tokens). Its `$id`
  is `https://neo4j.com/docs/ontology-graph-spec/3.1.0/schema.json`, the
  canonical URI of the latest released version — the one the root
  `schema` gate re-stamps accepted documents to; the gate accepts the
  canonical URI of every released version (today 1.0.0, 1.1.0, 1.2.0,
  2.0.0, 3.0.0 and 3.1.0, ADR-0744) and the validation always checks
  this schema's shapes, so a document of any stamp that names a removed
  type token is refused. The runtime copy the engine validates against is
  the one the published crate embeds — byte-identical to this file at the
  same release; this vendored copy is the human-readable source and the
  fixture the schema-shape tests walk, no longer the executed artifact.
- `example.json` — a **Relate-authored** document in the 1.1.0 shape —
  deliberately so: it is the re-stamp path's fixture, and 1.1.0 remains
  in the accepted range (ADR-0874 §1) — used as a validation fixture in
  this crate's tests. It is validation only: it deliberately contains
  library-valid constructs that `db.ontology.apply` rejects (a node
  with no identifying label, an empty endpoint and a `PROPERTY_TYPE`
  constraint), so it pins the accepted schema rather than
  convertibility (ADR-0364 §6, reworked for 1.1.0 by ADR-0487 §4, the
  revision recorded by ADR-0667, the engine swap by ADR-0744 §4). It
  covers every `Neo4jType` token, all four constraint types, the
  nullable/empty forms and every typed extension member. Its
  declarations stay inside the published library's core validation —
  the shapes that validation refuses (an empty existence-constraint
  property list, a negative endpoint count, a `pattern`+`one_of` pair,
  a mapping key the mapped element does not declare, a null inside a
  `custom` payload) are pinned by the refusal tests instead.
- `movies.json` — a movies ontology in the 1.1.0 shape, the converter's
  fixture (ADR-0667): applying its graph type creates 21 constraints —
  15 derived from the element types (the property type declarations,
  the `NOT NULL` existences, Movie's implied label and the four
  endpoint label references) and the 6 named `KEY`/`UNIQUE`
  definitions — and its descriptive fields produce exactly the seven
  skip reports the converter test pins (optional labels on Movie,
  one_of on Movie.genre, cardinality on ACTED_IN.to, and the aliases,
  description and reference decorations on DIRECTED and its score
  property).

Upstream still ships **no root-level `example.json`**: the pinned
README's curl URLs are stale. Upstream's
`go/model/testdata/graph-spec-example.json` is main-shaped but does not
validate against main's own schema — its relationship mapping entries
carry pre-2.0.0 endpoint spellings (`from.property`/`.to.property`
members the current `RELATIONSHIP` mapping shape replaced with
`from_node_identifier`/`to_node_identifier`, ADR-0874 §3) and are
rejected by the closed shape. It is not
vendored: verbatim it is invalid, and stripped it duplicates coverage the
authored example already provides.

Fetch command used to vendor the schema:

```sh
curl https://raw.githubusercontent.com/neo4j/graph-spec/5ff2c20aa7e428e7c563b17f573157293959a009/ontology-graph-spec.schema.json
```

Bumping the supported spec version is a new ADR: a crate pin bump (the
version facts, the runtime schema and the released list all ride it),
this vendored copy refreshed beside it, and a drift test flip
(ADR-0364 §1; done once by ADR-0487; the read-range gate and its
re-stamp are ADR-0744; the engine swap that made the crate the runtime
source is ADR-0744 §4).
