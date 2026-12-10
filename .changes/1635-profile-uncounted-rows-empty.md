### Changed

- `PROFILE` leaves an operator's `Rows` empty when the engine did not count
  them, instead of reporting the folded row (1) as a count. The multi-source
  reachability fold (`count(DISTINCT ..)` over a variable-length pattern) and
  the boolean existence probe (`count(DISTINCT x) > 0`) cannot know the rows
  their `MATCH` matched, so the table shows `-`, the plan document's
  `actual.rows` is `null`, the Neo4j-shaped `records` field is omitted, and no
  `EstimationMiss` is raised against a measurement that does not exist. Time,
  store reads and memory of the operator stay measured. In the Rust API
  `ClauseMetrics::rows` is now an `Option<u64>`, and the Go, Java, Swift and
  JavaScript plan types and the Python plan document represent it as absent
  (ADR-0866).
