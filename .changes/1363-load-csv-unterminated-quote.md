### Fixed

- `LOAD CSV` fails on a quoted field that is still open when the file ends, as Neo4j does (`Missing end quote at position <n>`, the character position of the opening quote). It used to read the rest of the file as one field and load the row; a write statement over such a file now rolls back instead of loading the folded row. Closed quotes, `""` escapes and multi-line quoted fields are unchanged.
