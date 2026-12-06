### Added

- Relationship patterns accept the openCypher Unicode dash and
  arrowhead spellings exactly where the grammar admits them: `MATCH
  (a)-[r]–(b)` parses and runs, every position mixing the ASCII and
  Unicode spellings freely (`⟨–`, `<–`, `–[r]–⟩`), while arithmetic
  minus, unary minus, `-=` and list-slice negatives still reject a
  Unicode dash as `InvalidUnicodeCharacter`.
