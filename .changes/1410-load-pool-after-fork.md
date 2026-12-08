### Fixed

- A process forked after a store had loaded in parallel no longer hangs in its
  first `connect`: the load pool forgets worker senders inherited from the
  parent and spawns its own (e.g. Python `multiprocessing` with `fork`).
