### Fixed

- A list element and a projection item's aggregate are typed at compile
  time as operands: `WITH ['a'] AS l RETURN l[0] * 2`,
  `RETURN ['a'][5] * 2` and `RETURN collect(1) * 2` are `Type mismatch`
  syntax errors (naming `String` or `List<Integer>`) instead of a
  run-time type error or `null`, and `RETURN [1][0] OR true` is the
  boolean-position mismatch.
