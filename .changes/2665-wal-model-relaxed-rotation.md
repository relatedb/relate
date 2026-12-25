### Notes

- The storage WAL state-machine proptest now drives `Wal::rotate_relaxed` (ADR-1011) as a
  `RotateRelaxed` transition and a kill inside it, held to the model's LSN, record digest and
  segment count among appends, syncs, checkpoints, reloads, power cuts and kills. Test-only: no
  engine change.
