---
type: adr
area: ecosystem
claim: cd12ca47e5bcfd7e90a75e1ede261e8b51d08b47
date: 2026-12-09
deciders: the maintainers
name: 0863-folder-codec-file-selection-and-spec-mappings
status: accepted
tags:
  - extensions
  - ontology
  - storage
title: Folder codecs select their own files, and the structured codec maps through the ontology's data source tables and mappings
REFERENCES:
  - "[[adr/0834-folder-codec-extensions]]"
SUPERSEDES:
  - "[[adr/0837-folder-codec-commit-gate-and-ontology]]"
---

# ADR-0863: Folder codecs select their own files, and the structured codec maps through the ontology's data source tables and mappings

## Context

The `structured` codec ([ADR-0837](./0837-folder-codec-commit-gate-and-ontology.md)
§5) reads its mapping from a language of its own under
`extensions.custom.structured`. The Ontology Graph Spec already models
the same thing: `data_source_tables` describe tabular sources and
`data_source_mappings` map their rows to nodes and relationships. Two
models for one job drift, and the custom one covers only YAML and JSON.
CSV files, line files (`.env`, `CODEOWNERS`) and documents are the same
shape once seen as tables of rows.

The host also decides alone which files a codec sees: by extension
([ADR-0834](./0834-folder-codec-extensions.md) §5), never a hidden file.
`.env` and extension-less `CODEOWNERS` never reach any codec, and a
codec whose mapping names a few files still receives every file of its
extensions.

## Decision

1. **The spec's mappings replace `custom.structured`.** The codec reads
   `extensions.data_source_tables` and `extensions.data_source_mappings`;
   the custom language is removed. `NODE` and `RELATIONSHIP` mappings
   are supported; a `QUERY` mapping refuses the compile; `mode` and
   `depends_on` are accepted and ignored. With one mapping list the
   codec uses it; with several, `extensions.custom.relate.mappings` names
   the one to use, and without that name the compile refuses — the spec
   allows overlapping lists (initial load, incremental).
2. **A table is a view over files.** The spec gives `PropertyMapping`
   and `TargetMapping` no extension slot, so the view lives on the table
   and its columns, under `custom.relate`: `files`, a glob (default the
   table id); `format`, one of `csv`, `lines`, `json`, `yaml` (default
   by extension); for `lines`, a `template` splitting a line into
   columns and a `skip` pattern for lines that are no rows; for
   documents, a `rows` path selecting each row. A column's
   `custom.relate.path` locates its cell (default the member of its
   name), with bindings for the entry names and indexes the `rows`
   wildcards bind and for the file. A cell without a declared type is a
   string; a declared type is parsed from the cell's text, so `0012`
   stays a string unless declared otherwise.
3. **Identity and joins.** A node mapping's `key` is required, its
   properties `STRING` or `INTEGER`; a node's element key is its file
   plus its key values (a document row keeps `file#path`), so reordered
   rows keep their ids. A relationship resolves its ends by matching the
   `from_node` and `to_node` columns against the end nodes' keys. A
   relationship mapped from a node's own table is a foreign-key cell of
   that row; from another table, each relationship is a row of that
   join table.
4. **Write-back stays minimal.** Untouched rows stay byte-identical: the
   codec scans CSV by byte position (RFC 4180, a BOM, the header row)
   and lines by line, and applies every edit through the one span
   splice of the YAML kit, which refuses overlapping edits. Unexpressible
   edits still refuse at commit (ADR-0837 §1).
5. **The codec selects its files.** `relate-codec/1` gains `select`:
   the host walks the folder, offers every candidate path (with the
   ontology to a codec that asks for it) and reads and sends only the
   paths the codec answers; an answer outside the offer is a protocol
   failure. The decision is per path, so the host may offer any subset;
   a codec on the Rust kit that keeps the default selects by its
   `fileExtensions`, which stay in the handshake. The walk now offers
   hidden files, never a hidden directory (`.relate/` and `.git/` stay
   unwalked), never the store's own files. The selected files are the
   store's guarded set; a patch writes or deletes only selected files,
   and a write to a path the folder does not hold yet is offered to
   `select` first and refused unless selected.
6. **Examples are tests.** Each source type ships as a runnable folder
   (`ontology.yaml`, data files, `run.sh`) under the codec's `examples/`,
   and the end-to-end tests open the same folders.

## Alternatives considered

- **Keep `custom.structured` beside the spec's mappings.** Rejected: two
  models for one job, and the custom one has no tabular sources.
- **Per-property extras on the property mappings.** Rejected: the spec
  closes those shapes; a strict parse refuses them and
  `db.ontology.set` drops them.
- **Row position as identity.** Rejected: a sort or an inserted row
  would move every id after it.
- **The host matches the mapping's globs.** Rejected: the host would
  interpret a codec's mapping, which ADR-0837 §5 keeps codec-owned.
- **Wider extension lists, or file names in the handshake.** Rejected:
  every codec would receive every such file whatever its mapping names,
  and a fixed list cannot follow the ontology.
- **A CSV library.** Rejected: none the extensions group may link
  reports byte spans, and minimal edits need them.

## Consequences

- One mapping model across CSV, line, JSON and YAML folders, written in
  the spec's own vocabulary; ontologies using `custom.structured` must
  be rewritten.
- `.env`, `CODEOWNERS` and other dotfiles become codec input when a
  codec selects them; every codec answers one more call per open.
- A file outside the selection is neither read nor guarded; a new file a
  codec would select joins at the next open.
- The `select` step (§5) ships with the engine side of the folder codec
  seam; the `structured` codec's mapping (§1–§4) and its examples (§6)
  ship with the codec in a follow-up change.
- ADR-0837 §5 is superseded; its §1–§4 stand. ADR-0834 §5 gains
  `select`, and §7's patch-path rule allows a hidden file name outside
  a hidden directory, limited to selected files.
