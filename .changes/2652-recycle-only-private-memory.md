### Notes

- An automatic checkpoint skips the snapshot dump only for a private `:memory:` store. A store on a caller-supplied `MemoryVfs` now dumps before it recycles the WAL, so reopening that VFS no longer loses an acknowledged row (ADR-1048).
