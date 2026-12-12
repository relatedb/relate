### Changed

- Building a list or map inside an expression is faster. A list or map of
  scalars no longer pays the nested-depth walk, and a list comprehension no
  longer allocates a name per element. A 1M-step `reduce` over
  `head([x IN [s] | x])` runs about a third faster, a one-element list
  literal with `head` about a quarter faster, and a map-state `reduce` about
  a fifth faster.
