---
type: adr
area: ecosystem
claim: 6da62d72b8f2565fe13867fbb69d7e4a1b7ea615
date: 2026-12-08
deciders: the maintainers
name: 0834-folder-codec-extensions
status: accepted
tags:
  - checkpoint
  - extensions
  - storage
title: Folder codec extensions — a folder of foreign files opens as a live writable store through a codec child
REFERENCES:
  - "[[adr/0050-snapshot-codecs]]"
  - "[[adr/0103-engine-surfaces-testing-layout]]"
  - "[[adr/0406-markdown-vault-snapshot-codec]]"
  - "[[adr/0429-cli-extension-registry]]"
  - "[[adr/0434-first-party-extension-crate-group]]"
  - "[[adr/0447-extension-single-wire]]"
  - "[[adr/0623-engine-sidecar-dir-rename]]"
  - "[[adr/0837-folder-codec-commit-gate-and-ontology]]"
  - "[[adr/0863-folder-codec-file-selection-and-spec-mappings]]"
---

# ADR-0834: Folder codec extensions — a folder of foreign files opens as a live writable store through a codec child

## Context

The markdown vault codec ([ADR-0406](./0406-markdown-vault-snapshot-codec.md))
proved that a folder of human-owned files can be the snapshot of a live
store: the engine loads the files into a graph, replays its WAL on top,
and a checkpoint writes back only the files whose content changed —
copy-on-write journaled, guarded against external edits, with the
engine's own state in the `.relate/` sidecar
([ADR-0623](./0623-engine-sidecar-dir-rename.md)).

The same shape fits other folders people keep in version control:
configuration files, data files, documents in other text formats.
Compiling one codec
arm per format into the engine does not scale, and the engine cannot
depend on a format parser for every one of them (the dependency rules
of [ADR-0103](./0103-engine-surfaces-testing-layout.md)). The extension
program ([ADR-0429](./0429-cli-extension-registry.md),
[ADR-0447](./0447-extension-single-wire.md)) already spawns installed
children over a JSON-RPC stdio wire; a format codec is a natural new
kind of child.

What is not shared with the importer children is the direction of
control: an importer drives the host (the child is the MCP client), but
a codec is driven by the host at open and at every checkpoint. And the
safety the markdown codec earned — crash recovery, the external-write
guard, byte-identical skips — must not be re-implemented, or skipped,
by every codec author.

## Decision

### 1. The seam: a `FolderCodec` trait in the storage layer, injected

`relate-storage` defines a `FolderCodec` trait with two operations —
decode folder files into a keyed graph, encode the checkpoint cut plus
the original files into a patch — and a store opens a folder through an
implementation handed in via `OpenOptions`. A call fails with a typed
`FolderCodecError`: the codec's refusal (its `CodecError`, kind kept),
or a transport failure that never reached a codec answer; the host maps
it to the engine's storage error once, naming the codec and the step. The engine never spawns a
process and never links a format parser: the CLI provides the one
implementation that bridges to an installed codec child over the wire
of §5, and a test or an embedder may hand in an in-process one. The
engine stays process-free and WASM-safe; the boundary rules hold
unchanged (the engine links only engine crates, the CLI links the wire
kit, codec children link only engine leaf crates and the wire kit,
[ADR-0434](./0434-first-party-extension-crate-group.md)).

The exchange types and `FolderCodecError` live in the leaf crate
`relate-model` (`relate_model::folder_codec`), so the storage trait, the
CLI bridge and the codec children speak one set of types; `relate-wire`
gains a dependency on that leaf crate for them. The public `relate`
crate exposes the whole seam — the trait, its error and the exchange
types — under one module, `relate::folder_codec`.

### 2. Codec identity and selection

The snapshot codec vocabulary ([ADR-0050](./0050-snapshot-codecs.md))
gains one internal kind, `Folder`, for every external codec; the kind
stays a `Copy` enum with one compiled spelling per variant. The codec's
*name* and *version* live in the sidecar manifest
`.relate/manifest.json` as `codec_name` / `codec_version`, never in the
enum. Together they are the store's codec identity, one typed value: a
folder sidecar without both does not parse and refuses the open, and a
markdown sidecar never carries them.

The user names the codec, not the kind:
`relate -d DIR --snapshot-format NAME`, where `NAME` is not a built-in
codec name, resolves to the installed `kind: codec` extension of that
name. A folder whose sidecar names a codec reopens with it without the
flag. A named codec that is not installed fails the open naming the
codec — never a fallback to another codec.

### 3. The sidecar

A folder store keeps the markdown codec's layout: the WAL under
`.relate/wal/`, and `.relate/manifest.json` carrying the envelope
(`checkpoint_lsn`, `commit_ts`), the codec name and version, the
folder digest the external-edit guards compare, the engine state no
file can hold (`next_node_id`, `next_rel_id`, indexes, constraints),
and the key maps of §4. Files under `.relate/` are never handed to a
codec, and neither are the store-reserved root files (`relate.yaml`,
`relate.loaded.yaml`), whatever extensions the codec declares.

The markdown vault and the folder store are the two members of one
sidecar store family. Its machinery — the walk and its stat guards, the
dirty-WAL open guard, the guarded census, the journal and the journaled
apply, the manifest's read, write and probe, and the stable-id
restoration — is one codec-neutral module that names neither member;
each member supplies its guarded file class (which files it guards,
which it regenerates as views, the noun and the error its refusals
speak). The manifest is one shared core plus the writing member's own
record, flattened into the same flat JSON object: the markdown codec's
learned schema, body configuration and embeddings, nothing for a folder
store beyond its identity.

### 4. Keyed graph exchange; the host owns ids

A codec speaks keys, not engine ids. `decode` answers a `CodecGraph`:
nodes with a codec-chosen string `key` (stable across reloads of
unchanged files, unique in the folder), `labels` and `props`;
relationships with `type`, `start` and `end` node keys and `props`.
Property values use the engine's tagged value JSON, the same encoding
the JSON snapshot codec writes.

The host maps keys to engine ids through the sidecar: `node_ids`
(key → id) and `rel_ids` (relationship identity → id), mirroring the
markdown sidecar. A relationship's identity is
`(start key, type, end key, ordinal)`, JSON-encoded so no key or type
spelling makes two identities collide; the ordinal ranks equal triples
by their persisted properties, then by decode position. A key the map
does not hold gets a fresh id.
WAL replay therefore lands on the same ids however the codec orders its
output.

`encode` receives an `EncodeGraph`: every node with its engine `id` and
its `key` (absent for a node created since the last load), and every
relationship with its `id` and its endpoint ids. The codec's
`FolderPatch` answers with `keys`, the key of every node that had none
or whose key changed, so the host's maps stay current across the
checkpoint. Every property map the host hands over is first proven
encodable through the exchange's own value encoder, so a value no codec
can receive (a NaN or infinite float, an out-of-range temporal) fails
the checkpoint as a storage error before the codec is called.

### 5. The wire: `relate-codec/1`

JSON-RPC 2.0 over the child's stdio, one message per line, the host the
client and the codec child the server. Three methods:

- `initialize` — params `{protocol}`; result
  `{protocol, codec: {name, version, fileExtensions}}`. The host and
  the child each require `protocol` to be `relate-codec/1`; a mismatch
  ends the session. `fileExtensions` (without the dot) select the
  folder files the host reads and hands over.
- `decode` — params `{files}`, every selected file as
  `{path, bytes}` with a `/`-separated folder-relative path and base64
  bytes; result a `CodecGraph`.
- `encode` — params `{files, graph}`, the files as last loaded and the
  `EncodeGraph`; result a `FolderPatch`.

The first request is `initialize`, exactly once; the wire has no
notifications. A codec refusal is a JSON-RPC error whose code names its
kind: `-32001` malformed (a file the codec cannot read), `-32002`
unsupported (a graph state the codec cannot express). Every line in
either direction is written through one encoder and capped at 256 MiB:
a frame that does not encode, or encodes past the cap, is a typed
error, never a panic; a child whose answer would cross the cap answers
`-32603` instead. The manifest's `protocol` for
`kind: codec` is `relate-codec/1` — one fact for the manifest and the
handshake, as for command-kind packages
([ADR-0447](./0447-extension-single-wire.md)). `relate-wire` carries
the records, the host's typed response decode, and the child's `serve`
loop; a codec in another language needs none of it.

### 6. The write contract: the codec computes, the host writes

A codec never touches the disk. `encode` returns the **full new bytes**
of each file it changes plus the paths to delete; the host applies the
patch with the markdown codec's machinery: it drops every write whose
bytes equal the current file, journals the old content of every file it
will overwrite or delete, writes atomically, publishes the sidecar
manifest last, and deletes the journal. Crash recovery, the
external-write guard and the byte-identical skip are therefore the
host's, inherited by every codec. A lossless codec answers an unchanged
graph with no writes; minimal edits are the codec's craft (byte patches
over the original text), not a host requirement.

### 7. Fail-closed rules

- A codec error, a protocol violation, a child that exits or exceeds a
  cap aborts the open or the checkpoint; at checkpoint, no file is
  touched.
- A patch path fails the checkpoint unless it is a canonical
  root-relative path (no absolute path, `..`, backslash, empty or `.`
  segment, and no `:` drive prefix or alternate data stream), outside
  every hidden directory, free of control bytes, never a segment a
  Windows host aliases to another file (a trailing dot or space, a
  device name such as `CON` or `COM1` with any extension, an 8.3
  short name's `~<digit>`), not a store-reserved root file, and one of
  the codec's files.
- A patch that keys one node twice, or writes a path that folds (case
  and Unicode normalization) onto another file of the folder, fails the
  checkpoint.
- A decoded duplicate node key, or a relationship endpoint naming no
  decoded node, fails the open.
- External edits while open, and a non-empty WAL over changed files at
  open, fail closed exactly as for the markdown codec
  ([ADR-0406](./0406-markdown-vault-snapshot-codec.md) §5).
- A plain folder never auto-detects as a store: only the flag or a
  sidecar naming a codec opens one.

## Alternatives considered

- **Compile each format into the engine as a codec arm.** Every format
  would add a parser to the engine and a release to ship it; rejected
  for the dependency rules and for an open-ended engine surface.
- **A global codec registry or `dlopen` plugins in the engine.** A
  registry still needs a process or a library loader in the engine;
  `dlopen` brings an unstable ABI and unsafe loading; rejected for
  keeping the engine process-free and WASM-safe.
- **An `External(String)` codec kind.** Breaks the `Copy`, const-built
  codec vocabulary every layout fact matches on; rejected for one
  internal kind plus the name in the sidecar.
- **Speak the codec wire as MCP tools.** The MCP mount puts the child
  in control; a codec is a server the host calls at open and
  checkpoint, so the MCP framing would be inverted and its tool
  envelope dead weight; rejected for a three-method JSON-RPC wire on
  the same framing and caps.
- **Let the codec exchange engine ids, or write files itself.** Ids
  known to the codec would leak engine allocation into every codec and
  break replay when its output order changes; a codec that writes the
  disk would re-implement, or skip, the journal and the guards;
  rejected for keyed exchange and a host-applied patch.

## Consequences

- A new folder format ships as an installed extension, with no engine
  change and no engine release. This decision ships the seam, the wire
  and the CLI's `codec` kind with no first-party codec; its end-to-end
  coverage runs a test-only codec child (`testing/relate-codec-fixture`,
  never released). The first first-party codec is decided by ADR-0837
  and ships in a follow-up change, and every format arrives as its own
  package.
- Every codec inherits crash recovery, the external-write guard and
  byte-identical skips; a buggy codec can refuse a checkpoint but
  cannot corrupt a folder.
- Encoding sends every selected file and the whole cut over a pipe at
  each checkpoint: a cold path, bounded by the 256 MiB line cap, which
  bounds the folder size a codec store supports.
- `relate-wire` is no longer std + serde_json only: it links the leaf
  `relate-model` for the exchange types.
- `serve` and `clone` targets naming an external codec, and the WASM,
  Python and FFI surfaces, are out of this decision's scope.

## Later references

- [ADR-0837](./0837-folder-codec-commit-gate-and-ontology.md) validates
  every local commit to a folder store with a dry-run encode before its
  WAL append, so a refused write fails its commit and never reaches the
  WAL (§7's checkpoint refusal stays as a backstop); and extends §5's
  wire additively: a codec answering `wantsOntology` receives the
  store's committed ontology as canonical JSON on `decode` and `encode`.
- [ADR-0863](./0863-folder-codec-file-selection-and-spec-mappings.md)
  adds a `select` method to §5's wire: the host offers every walked
  path, hidden files included (never a hidden directory), and reads only
  the paths the codec selects; `fileExtensions` stay as the Rust kit's
  default selection. §7's patch paths are limited to the selected files,
  and a hidden file name outside a hidden directory is no longer refused.
