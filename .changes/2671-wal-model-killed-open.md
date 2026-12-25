### Notes

- The storage WAL state-machine test gained a `KilledOpen` transition that kills
  the process inside the recovery open, on a twin of the disk a kill or a cut
  left before any open repaired it, and opens again; the second open must match
  a clean open of another twin (LSN, resident records, live segment count and
  the WAL directory's files). Two known engine defects of that open are pinned
  narrowly, counted and proven by controls: a segment missing after a kill past
  the tail trim, and a leftover temporary file after a kill during the trim.
  Test-only; no engine behaviour changed.
