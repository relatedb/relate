### Notes

- Engine: a hash-consed label-set table (lock-free id-indexed reads) and one
  node-label read accessor, ahead of storing a set id per node (ADR-0900).
  Internal: no behaviour, disk format or API change.
