### Fixed

- Folder-backed checkpoints (markdown vaults and folder codecs) now sync
  parent and surviving ancestor directories before publishing a rolled-forward
  manifest, and sync `.relate` before clearing or restaging a checkpoint
  journal so power loss during recovery cannot reorder journal removal past
  manifest publication or the next checkpoint's pre-image.
- Markdown checkpoints now bind committed ontology key declarations during
  schema regeneration so forward-declared labels use their declared key
  property on first write.

### Notes

- Promoted the markdown vault and synthetic folder codecs into the
  bounded-exhaustive `CrashVfs` recovery, cut, and fixpoint tiers, added
  markdown round-trip fidelity property testing and a shared engine-side
  `FolderCodec` round-trip and crash verification harness covering the
  `structured` codec, and accepted ADR-0406.
