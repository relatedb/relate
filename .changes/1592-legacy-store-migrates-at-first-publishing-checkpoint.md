### Changed

- A writable open of a store written by an older release no longer rewrites
  it when the session commits nothing: the upgrade to the current format
  now happens at the first checkpoint that publishes, so a read through a
  writable open (a CLI query without `--read-only`) leaves the file
  byte-identical and still readable by the release that wrote it. The first
  commit moves the write-ahead log onto a segment magic older releases
  refuse, so an older release never replays records it cannot read.
  `--read-only` / `read_only=True` never changed the store and still don't
  (ADR-0854).
