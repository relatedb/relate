### Fixed

- A relationship lookup whose id value sits on the left of the equality
  (`$x = id(r)`, `$x = elementId(r)`, or a literal) now seeks the
  relationship instead of walking every node's adjacency, the same plan
  the `id(r) = $x` spelling already produced. On a 4,096-relationship
  hub, `4095 = id(r)` drops from 8,193 db hits (4,097 node reads) to
  1 db hit. Results and plan operators are unchanged.
