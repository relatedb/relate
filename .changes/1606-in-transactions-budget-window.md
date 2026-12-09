### Fixed

- A long `CALL { … } IN TRANSACTIONS` loop whose body evaluates a per-node
  `EXISTS` no longer exhausts the nested-evaluation budget partway through
  on single-threaded engines (the WASM build): each batch is now its own
  budget window, so the statement commits every round it does natively.
