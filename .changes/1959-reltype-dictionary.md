### Notes

- Engine: relationship types now have their own dictionary with a typed
  `RelTypeId`, dense from 0 and read lock-free by index (ADR-0900); plan
  caching tracks rel-type changes independently of labels and keys.
  Internal: no behaviour, disk format or API change.
