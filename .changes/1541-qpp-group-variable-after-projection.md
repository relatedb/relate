### Fixed

- A quantified path pattern inside `EXISTS`, `COUNT`, or `COLLECT` in the
  `WHERE` or `ORDER BY` of an aggregating or `DISTINCT` projection can now
  declare a group variable reusing a name the projection dropped, instead of
  failing with `GroupVariableReuse` (REL8-3155).
