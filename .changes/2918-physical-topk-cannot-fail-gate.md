### Notes

- The physical lowerings that stop reading early (ordered top-k, and the single-row `min`/`max` aggregates) now hold
  the interpreter's raise-free contract: a statement whose projection can raise (`RETURN 1 / n.v, n.k ORDER BY n.k
  LIMIT 2`) is not lowered, and one whose residual `WHERE` conjunct can raise for the bound parameters (`WHERE 1 / n.v
  > $z`) opens on the interpreter. An error on a row beyond the page raises again instead of the page being returned.
