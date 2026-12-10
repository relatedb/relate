---
type: adr
area: engine
claim: 3b43a332b70b682da128d6b41b350c15d10989aa
date: 2026-12-08
deciders: the maintainers
name: 0837-folder-codec-commit-gate-and-ontology
status: superseded
status_note: in part by [ADR-0863](./0863-folder-codec-file-selection-and-spec-mappings.md)
tags:
  - extensions
  - ontology
  - storage
  - write-path
title: Folder codec stores refuse at commit, and the store's ontology reaches the codecs that ask for it
REFERENCES:
  - "[[adr/0642-pipelined-bolt-write-batch]]"
  - "[[adr/0649-vault-committed-ontology-file]]"
  - "[[adr/0667-ontology-procedure-parity]]"
  - "[[adr/0719-store-committed-config-file]]"
  - "[[adr/0834-folder-codec-extensions]]"
  - "[[adr/0863-folder-codec-file-selection-and-spec-mappings]]"
---

# ADR-0837: Folder codec stores refuse at commit, and the store's ontology reaches the codecs that ask for it

## Context

A folder codec ([ADR-0834](./0834-folder-codec-extensions.md)) is asked
to encode only at checkpoint. A write its files cannot express is
already in the WAL by then: the checkpoint refuses, every reopen replays
the same write, and the store is stuck until someone edits the WAL away.

Folders of plain YAML and JSON — compose files, package manifests — have
no fixed graph shape; a codec for them needs the user's mapping. The
store's ontology document ([ADR-0649](./0649-vault-committed-ontology-file.md))
is the schema a store already commits, but only the markdown codec can
locate it (`relate.yaml`'s `markdown.ontology`,
[ADR-0719](./0719-store-committed-config-file.md)), and a codec child
links no ontology parser (the extensions group's dependency rule).

## Decision

1. **The commit gate.** Every local commit to a folder store — an
   autocommit statement, an explicit transaction, each batch of
   `CALL { … } IN TRANSACTIONS` and of a bulk load — dry-run encodes the
   store's post-commit state before its WAL append. A refusal fails the
   commit with a typed codec-refused error that keeps the codec's kind
   (`malformed`, `unsupported`): nothing reaches the WAL, no file is
   touched, earlier committed batches stand. A per-store folder commit
   lock spans validation through append, so commits to a folder store
   serialize; folder stores are local and single-writer, and the
   serialization buys a check against the exact state that lands. A
   commit waiting for the lock stops on its cancellation and its
   statement deadline. A folder store opens no pipelined write batch
   ([ADR-0642](./0642-pipelined-bolt-write-batch.md)): a batch's statements
   answer before their one commit, so each commits — and is refused —
   on its own. The refusal classifies by its kind: `unsupported` as the
   write's constraint failure, `malformed` as the store's own storage
   refusal. Replicas apply without validating. The checkpoint refusal of
   ADR-0834 §7 stays as a backstop. The host may keep one codec session
   open per store across calls; the wire already serves many requests
   per session.
2. **A codec-neutral ontology locator.** `relate.yaml` gains a top-level
   `ontology:` key, a store-root-relative path with the bounds and
   canonicalization of `markdown.ontology`, consulted by the markdown and
   folder codecs and inert on the others. `markdown.ontology` stays an
   accepted alias: both naming different files is a refusal naming both.
   Absent a locator, the fixed root spellings `ontology.yaml` and
   `ontology.json` apply as before, and more than one source stays one
   ambiguous-source refusal. The format version stays 1: the key is
   additive, and an engine that does not know it refuses the file loudly.
3. **The ontology reaches opted-in codecs.** For a folder store the host
   resolves and validates the committed document exactly as for a vault,
   applies its mapping facts (graph type, indexes) the same way, and sends
   the canonical JSON ([ADR-0667](./0667-ontology-procedure-parity.md))
   as `ontology` on `decode` and `encode` to a codec whose `initialize`
   answer carries `wantsOntology: true` — never to any other, parsed
   from the bytes the external-edit guard just checked and the locator
   the load resolved, so no commit re-reads either. The
   ontology file and `relate.yaml` are user-owned: never offered to a
   codec as data, never a patch path, and covered by the external-edit
   guard, so an edit while open refuses like any guarded file. After
   the decode, every folder store's open — whatever the codec — checks
   the loaded graph against the store's current graph type with the
   validate-first scan `db.ontology.apply` runs, and the first node or
   relationship breaking a derived constraint refuses the open naming
   its codec key, the property and the constraint: a file value the
   graph type refuses fails where it was read, never at a later,
   unrelated write.
4. **Additive within `relate-codec/1`.** `wantsOntology` is optional in
   the codec identity (absent means false) and `ontology` is optional in
   the call params (absent when not sent). A codec that never opts in sees
   the wire unchanged; no protocol bump.
5. **The mapping lives in `extensions.custom.<format>`.** The ontology's
   extension members are closed except `custom`, so a codec reads its
   mapping from `custom` under the format name it is selected by; the
   host never interprets it. The first such codec, `structured`, reads
   YAML and JSON with per-type mappings: a file glob, a path in a small
   invertible subset of JSONPath selecting each node, property paths,
   references with scalar templates, and an optional insert template for
   creates. An edit a mapping cannot invert is refused at commit. The
   codec reads each mapped property in the type the ontology declares
   for it, by lossless steps only — an integer as a declared float, a
   declared temporal type's ISO-8601 text as that value — and refuses
   the decode on any other mismatch, naming the file, path, property
   and both types; a read value keeps its file text until it is edited.
   The language is the codec's contract, specified in the extensions
   spec.

## Alternatives considered

- **Leave refusal at checkpoint and add a WAL repair tool.** Rejected: a
  store that needs a repair step after an ordinary edit is still stuck.
- **Codec-declared rule tables the engine checks at commit.** Rejected:
  a second, drifting description of what the codec's encode already
  decides.
- **Validate without the commit lock.** Rejected: two concurrent commits
  each validate against a state the other changes.
- **A `relate-codec/2` bump.** Rejected: it breaks every installed codec
  for an opt-in only one codec needs.
- **The child reads the ontology file itself.** Rejected: it would need
  the ontology parser and the locator, duplicate the host's validation,
  and read a file the guard owns.
- **Reuse `markdown.ontology` for folder stores.** Rejected: the
  namespace names one codec; the locator is a store fact.
- **Full JSONPath, or a separate mapping file.** Rejected: filters and
  recursive descent are not invertible, and a second schema file needs a
  second locator.

## Consequences

- A refused edit never reaches the WAL; a folder store cannot get stuck
  on its own writes.
- A folder whose files hold a value the store's graph type refuses does
  not open; the refusal names the file and path to fix.
- Every commit to a folder store pays one encode of the folder, bounded
  by the folder size ADR-0834 already caps; commits to one folder store
  serialize.
- `structured` is the first first-party codec, the
  `storage-codec-structured` package
  (`extensions/relate-storage-codec-structured`). It ships in a
  follow-up change: §1–§4 (the commit gate, the open-time graph-type
  check, the ontology opt-in and the locator) ship first, covered by the
  test-only codec child, as ADR-0834's seam was.
- ADR-0834 is amended: §5's wire gains the opt-in, §7's fail-closed rules
  gain the commit-time refusal. ADR-0719's decision 2 gains the top-level
  key, with `markdown.ontology` its alias.
- A store whose `relate.yaml` uses `ontology:` needs an engine that knows
  the key; an older one refuses the file naming the key.

## Later references

- [ADR-0863](./0863-folder-codec-file-selection-and-spec-mappings.md)
  supersedes §5: the `structured` codec maps through the ontology's
  `data_source_tables` and `data_source_mappings`, with its table views
  under `custom.relate`, and `extensions.custom.structured` is removed.
  §1–§4 stand.
