### Fixed

- A store opened on a caller-supplied in-memory VFS (`Database::open_vfs`) could lose an acknowledged commit when the VFS was reopened after a killed commit or checkpoint: its automatic checkpoint recycled the WAL without writing a snapshot. Only a private `:memory:` store skips the snapshot now; every other store dumps before it recycles, rotates at the durable bounds (10 000 commits or 64 MiB), and an idle one skips an automatic checkpoint with nothing to publish (ADR-1048).
