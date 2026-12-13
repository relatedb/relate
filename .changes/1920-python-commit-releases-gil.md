### Fixed

- Python: `Connection.commit()`, `begin()`, `rollback()` and the memory and count introspection calls release the GIL during the engine call, so other threads and asyncio loops keep running while a transaction's WAL sync completes. Thread affinity is unchanged.
