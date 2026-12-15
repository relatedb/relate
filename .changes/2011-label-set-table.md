### Notes

- Engine: a node stores its labels as a 4-byte interned set id (ADR-0900
  decisions 7-9). One hash-consed table owns each distinct label set, its
  sorted ids and one lazily built shared label-name list; the per-node label
  vectors, the stub-label cache and their byte accounts are gone, and the
  per-node label storage and its charge drop with them. Internal: no disk
  format or API change.
- `labels(n)` now returns a node's labels sorted by name, not in creation
  order, so the order is the same before and after a restart. openCypher leaves the
  order unspecified; a query that needs one spells `ORDER BY`.
