### Fixed

- A property value whose range-index key exceeds Neo4j's 8175-byte cap
  (a string over 8164 UTF-8 bytes) now fails the statement when it lands
  on a property a range index or a uniqueness/key constraint covers,
  with the `ArgumentError` message naming the index and the computed
  size; the same value on a non-indexed property, or under a text index
  alone, still commits.
