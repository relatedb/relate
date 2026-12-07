### Added

- Read-only and ephemeral opens (`--load`, `--read-only`, `serve --read-only`,
  `clone`, and `open_vfs`) now load never-bootstrapped markdown vaults directly
  into memory with zero disk mutations — no `.relate/`, `.relate.lock`,
  `.relate.writer`, or WAL files are created on the source directory
  (ADR-0807). Unbootstrapped vaults auto-detect from non-hidden `.md` files or
  committed ontology files (`ontology.yaml`, `ontology.json`, `relate.yaml`
  `markdown.ontology`); empty or non-markdown directories require explicit
  `--snapshot-format markdown`, and `--read-only=live` refuses unbootstrapped
  vaults.
