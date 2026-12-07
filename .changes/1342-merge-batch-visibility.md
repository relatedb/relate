### Fixed

- CREATE/MERGE visibility across the 1,024-row batching boundary: a clause
  that reads the graph after a writing clause in the same statement now
  sees every write of that clause, not only the batches streamed so far —
  `UNWIND range(0,1024) AS x CREATE (e:P {x:x,y:0}) MERGE (:P {x:e.x+1,y:0})`
  creates one node per distinct x (1,026) instead of duplicating the
  boundary key (1,027, or a NODE KEY constraint violation). Readers over
  streams without pending writes (an `UNWIND` feed into `MERGE`) keep the
  same streaming behavior.
