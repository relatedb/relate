### Fixed

- A pre-verb `--snapshot-format` on a lifecycle verb is now a usage error
  (exit 2) instead of a silently-dropped flag: `relate --snapshot-format
  json clone a b` used to exit 0 and leave the clone at the source codec.
  `clone` and `serve` name their own spelling (`clone --to-snapshot-format`,
  `serve --snapshot-format`); `info`, `push`, `pull`, `import`, `run`,
  `extension` and `agent-context` state the refusal. The statement
  session still takes the flag. A pre-verb `--read-only` before `push`
  or `clone` is a usage error as well, with a regression pin.
