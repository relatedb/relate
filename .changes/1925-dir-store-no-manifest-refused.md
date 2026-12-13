### Fixed

- A directory store whose `manifest.json` is missing while its snapshot parts remain is refused in every open mode with a storage error naming the missing manifest and the recovery (restore it, or remove the stray parts after checking `wal/`). It was read as empty, and the next writable open's orphan sweep then deleted every part.
