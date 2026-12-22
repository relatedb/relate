### Fixed

- A store whose WAL segment carries a zero-filled unsynced tail after a
  power loss — file systems that extend a file's length before writing
  its data — now opens and recovers the durable prefix instead of
  failing with `invalid WAL payload length 0`.
