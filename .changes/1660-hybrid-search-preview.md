### Added

- Hybrid search (`COMBINE (...) USING WRRF` in `SEARCH`, ADR-0379) is
  available again behind the `hybrid-search` preview opt-in
  (`RELATE_PREVIEW=hybrid-search`, `--preview hybrid-search`,
  `OpenOptions.preview`, or `relate.yaml`, ADR-0756). Without the opt-in,
  `COMBINE` fails closed naming `RELATE_PREVIEW=hybrid-search`.
