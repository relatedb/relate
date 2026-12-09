### Fixed

- `EXISTS` / `NOT EXISTS` bodies over unbounded path patterns hang no
  more: a `WHERE` conjunct naming two variables, a self-target
  (`(s)-[:R*]->(s)`), a sole quantified group (`((x)-[:R]->(y))+`) and a
  body closed by a trailing `RETURN` now ride the frontier evaluation —
  halting at the first witness for true verdicts, terminating at the
  reachability fixpoint for false ones — where they previously hung the
  statement on cyclic graphs. Answers on shapes that answered before are
  unchanged.
