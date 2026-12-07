### Added

- Markdown vaults' `relate.yaml` gains `markdown.exclude`: a list of
  vault-root-relative glob patterns (`*` within a segment, `?` one
  character, a whole `**` segment zero or more; a pattern matching a
  path or any ancestor directory excludes the subtree) keeping
  untrusted raw drops — clipped articles, templates, exports — out of
  the vault walk. Excluded paths are never parsed (a
  malformed-frontmatter drop no longer refuses the open), guarded,
  journaled, rendered into, pruned or counted; the checkpoint refuses
  a plan that would write into one; and `SHOW SETTINGS` reports the
  resolved list as `relate.markdown.exclude` (a JSON array, one row
  while non-empty) on the markdown store that declared it.
