### Added

- Folder codec extensions: a `kind: "codec"` extension package opens a
  folder of foreign files as a live, writable store.
  `relate -d DIR --snapshot-format FORMAT` (and
  `relate serve --snapshot-format FORMAT`) accepts any installed codec's
  `format` beside the built-in codec names; the codec picks the files it
  reads (hidden files only when its handshake asks for them), and each
  checkpoint writes back only the files whose bytes changed. The store's `.relate/` sidecar records the
  format, so the folder reopens, or serves, with that codec without the
  flag; an unknown format or an uninstalled recorded codec fails with
  exit 2. `extension install`, `list`, `remove` and `check` handle codec
  packages, and `check` runs the codec handshake. First-party codecs
  ship separately as installable packages.
- A store can name its folder codec in `relate.yaml`:
  `folder.codec: lines`, or `{name: lines, version: '^1.2', sha256: …}`
  to pin the package's version and executable. The store then opens
  with that installed codec and no flag, from the CLI and `serve`, the
  Python package and the C ABI with the clients that wrap it; a codec
  that is not installed, or an installed one outside the pin, refuses
  the open before the folder is touched. Only installed packages ever
  run, and a broken extension of another kind never blocks an open.
  A declared codec binds the store: an open asking for another one
  (`--snapshot-format`, `RELATE_SNAPSHOT_FORMAT`, or the snapshot codec
  option) refuses, naming both. `folder.codec` has one spelling —
  `markdown.codec` is refused — and the browser (WASM) build refuses a
  store that names a codec it does not have built in.
- A codec child runs isolated: in its package directory, with an
  allowlisted environment (`PATH`, `HOME`, locale and temp variables),
  as its own process group, and a codec that keeps crashing stops being
  restarted until the store is reopened. A package directory writable
  by its group or others, or an executable that resolves outside it, is
  refused before the codec starts, and the view file names a codec
  declares are checked at its handshake.
- A codec declares where it refuses: at `commit` (the default),
  `checkpoint`, or never (`total`). For a codec refusing at commit,
  every commit — autocommit, explicit transaction, each
  `IN TRANSACTIONS` or bulk batch — is checked by the codec before it
  reaches the WAL, against the writes pending since the last checkpoint
  and only the files the codec asks to read, so commit cost does not
  grow with the folder: an edit the codec cannot write back fails the
  statement with exit 6 (`folder codec 'F': unsupported: …`),
  nothing is written, and the store reopens as it was. A file the codec
  cannot read refuses the open (exit 1).
- `relate.yaml` gains a `folder:` section for the keys every folder
  store reads, markdown vaults included: `folder.ontology` and
  `folder.exclude`. `markdown.ontology` and `markdown.exclude` stay
  their aliases, and the two spellings declaring different values
  refuse the open.
- A folder store's committed ontology is found through
  `folder.ontology`, else the root `ontology.yaml` or `ontology.json`;
  more than one source refuses the open. The ontology is the store's
  graph type, checked against the loaded files at open, and is sent to
  a codec that asks for it.
- `folder.exclude` keeps paths out of every folder store's walk, not
  only a markdown vault's.

### Changed

- Markdown vaults are read and written by the built-in markdown folder
  codec, through the same host as installed codecs. Existing vaults open,
  replay and checkpoint unchanged; their sidecar keeps its keys and is
  rewritten in the new form at the next checkpoint. A vault's
  `relate.yaml` and committed ontology are now guarded like its notes:
  editing either while uncheckpointed writes are pending refuses the
  open. Markdown refusals read `folder codec 'markdown': malformed: …`
  (a note it cannot read, exit 1) or `… unsupported: …` (a graph it
  cannot write, exit 6). A checkpoint refused for a missing label, a
  missing or colliding key, or a reserved file name now exits 6
  (`validation_error`) instead of 1, and Bolt/HTTP clients see the
  constraint-validation status instead of a storage error. Every folder
  codec refusal drops the word `refused` (`folder codec 'F': <kind>: …`).
- A markdown checkpoint refuses two parallel relationships with the same
  source, type, target and properties instead of silently collapsing
  them into one link.

### Fixed

- `SHOW SETTINGS` reports a store's exclusion list as
  `relate.folder.exclude`, matching the `relate.yaml` key that declares
  it, instead of `relate.markdown.exclude`.

### Notes

- The folder codec trait, its exchange types and the codec provider
  live in the leaf crate `relate-model`; the markdown codec moves out
  of `relate-storage` into its own crate, `relate-codec-markdown`, on
  that trait (a boundary rule keeps it to `relate-core`, `relate-model`
  and `relate-markdown`); the codec child bridge moves out of the CLI
  into `relate-codec-host`, shared by the CLI, Python and the C ABI.
