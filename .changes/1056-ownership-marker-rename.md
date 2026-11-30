### Changed

- Native store directories now carry `.relate.lock` / `.relate.writer`
  ownership markers with `RELATE-LOCK-v1 root|wal` role bytes instead of
  the pre-rename `.cypherlite.*` spelling; a store still carrying the
  legacy spelling is adopted in place at its first writable open, and a
  read-only open of an un-adopted store refuses naming that repair
  (ADR-0738).

### Notes

- CI: `relate-import` joins the storage test shard — the crate had
  silently lost all PR test coverage when it landed; the shard-coverage
  guard fails every open PR, and main's push pipeline never runs the
  bats lane, so main carried the gap invisibly.
