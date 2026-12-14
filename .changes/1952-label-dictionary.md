### Notes

- Engine: node labels now have their own dictionary with a typed
  `LabelId`, dense from 0 and read lock-free by index; relationship types
  and property keys follow in later slices (ADR-0900). The plan-time
  token seam is kind-aware (`Token<K>`). Internal: no behaviour, disk
  format or API change.
