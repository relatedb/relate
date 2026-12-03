### Fixed

- An aggregate nested inside another aggregate now rejects at compile time
  wherever the nesting hides — through a `CASE` arm, through a scalar
  wrapper's arguments (`size(collect(sum(x)))`), and inside a `CALL { … }`
  subquery body or a UNION arm beyond the head — with the same
  "aggregation functions cannot be nested" error the direct spelling
  raises, instead of silently answering `null` or `0`.
