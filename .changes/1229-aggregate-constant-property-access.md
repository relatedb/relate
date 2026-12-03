### Fixed

- An aggregate combined with a constant that has a property access —
  `count(*) * {a: 1}.a`, `count(*) * date('2024-01-01').year`,
  `count(*) * point({x: 1.0, y: 2.0}).x`, and arithmetic over one —
  is now accepted and answers the constant's value instead of the
  `non-aggregated expression must be a grouping key` rejection, exactly
  like the call and indexing shapes the check already admitted
  (`count(*) * size('abc')`, `count(*) * [1, 2][0]`); properties of
  real variables, and of parameters, keep rejecting as before.
