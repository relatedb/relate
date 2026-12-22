### Fixed

- A store that crashed across a snapshot-mode (relaxed) WAL rotation, or
  after a restart before the next rotation, now recovers the durable
  prefix instead of losing an earlier commit beneath a later synced one.
