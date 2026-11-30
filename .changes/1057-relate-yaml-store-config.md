### Added

- A store may carry `relate.yaml` at its root — a markdown vault, a native
  directory, or in-band inside a `.rl` bundle — declaring the preview features
  its clients admit (`preview: [ontology]`). Every open of the store resolves
  them with no environment variable or flag, as an additive union with
  `RELATE_PREVIEW` and the new typed opt-in; an unknown key, feature name, or
  format version refuses the open naming the file. An empty or comment-only
  file declares nothing. `relate clone` carries the file into the clone, and
  into a markdown vault also the committed ontology file (`ontology.yaml`, or
  the file `markdown.ontology` names) at the same path (ADR-0719).
- To set or change a `.rl` bundle's config, put a `relate.yaml` next to the
  `.rl` file: the next writable open validates it, stores it in the bundle,
  and renames it `relate.loaded.yaml`. An empty `relate.yaml` clears the
  bundle's config; a read-only open leaves the file for the next writable one.
- The typed preview opt-in: `--preview NAME[,NAME]` on `relate query` and
  `relate serve`, `preview=` on the Python `connect`/`Connection`/`Database`,
  and a `preview` parameter on the wasm `RelateDb` constructor and `open` —
  the only preview source a wasm page has. A repeated `--preview` adds to the
  set.
- `SHOW SETTINGS` lists one `relate.preview.<name>` row per enabled feature,
  its description naming which sources enabled it, and runs from any namespace.
- `markdown.ontology` in `relate.yaml` relocates a vault's committed ontology
  file; a JSON Schema for the file ships at
  `relate/relate-storage/schema/relate-yaml-1.schema.json` for editor
  validation.

### Changed

- A markdown vault's committed `ontology.yaml` no longer installs the ontology
  document (`db.ontology.get`, `Database::ontology_document`) unless the
  `ontology` preview feature is enabled by some source — declare it in the
  vault's `relate.yaml` to keep the previous behavior. The file's key
  bindings, relationship vocabulary, graph type and indexes still apply on
  every open.
