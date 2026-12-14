### Changed

- Safe mode's unbounded-read refusal now says why a grouped aggregate such as
  `MATCH (n:Person) RETURN n.name, count(*)` is refused (a grouping key beside
  an aggregate is one row per distinct key) and what to do: add `LIMIT <n>` or
  return only aggregates. It no longer tells the user to "return an aggregate"
  when the statement already does. The rule is unchanged; the Rust, CLI and
  limitations docs say the same.
