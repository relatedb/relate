### Added

- Folder codec extensions: a `kind: "codec"` extension package opens a
  folder of foreign files as a live, writable store.
  `relate -d DIR --snapshot-format FORMAT` (and
  `relate serve --snapshot-format FORMAT`) accepts any installed codec's
  `format` beside the built-in codec names; the codec picks the files it
  reads, hidden files included, and each checkpoint writes back only the
  files whose bytes changed. The store's `.relate/` sidecar records the
  format, so the folder reopens, or serves, with that codec without the
  flag; an unknown format or an uninstalled recorded codec fails with
  exit 2. `extension install`, `list`, `remove` and `check` handle codec
  packages, and `check` runs the codec handshake. First-party codecs
  ship separately as installable packages.
- Every commit to a folder store — autocommit, explicit transaction,
  each `IN TRANSACTIONS` or bulk batch — is encoded by the codec before
  it reaches the WAL: an edit the codec cannot write back fails the
  statement with exit 6 (`folder codec 'F' refused: unsupported: …`),
  nothing is written, and the store reopens as it was. A file the codec
  cannot read refuses the open (exit 1).
- A folder store's committed ontology is found through `relate.yaml`'s
  new top-level `ontology:` key (`markdown.ontology` stays its alias),
  else the root `ontology.yaml` or `ontology.json`; more than one source
  refuses the open. The ontology is the store's graph type, checked
  against the loaded files at open, and is sent to a codec that asks
  for it.
