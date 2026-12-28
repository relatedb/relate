### Changed

- A read-only or ephemeral open of a store with RANGE indexes uses about 160
  fewer bytes of memory per indexed node (374 to 212 bytes per node in a
  1M-node measurement that includes the node records): the per-node reverse
  maps only a write needs are no longer built. Query results are unchanged;
  `RELATE_RANGE_REVERSE_MAPS=on` builds them anyway for comparison. Reported
  in #2632.
