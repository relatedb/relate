### Changed

- The `--logical-graph-size-limit` refusal now reads `capacity exceeded:
  used=U limit=L requested=R (raise --logical-graph-size-limit)`, naming
  the refused write's size and the flag; the earlier text stays a prefix.
  The top-level help states the cap refuses growing writes only.
