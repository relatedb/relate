### Added

- `relate import` builds a new store from neo4j-admin-style CSV or Parquet
  files (local paths, globs, or http(s) URLs) in one streaming pass: delimiter
  and column types are detected, ids resolve across files, and the store opens
  with a clean WAL and a range index per named id property. An existing target
  exits 5, rejected input exits 6 with the file and line (ADR-0724).
- Parquet inputs keep their own column types; plain column names are mapped
  with a two-row name-mapping file or an inline
  `--nodes 'Tag={tagId:ID(Tag)=Id; name=TagName},tags.parquet'` mapping.
- Parquet dates and timestamps import as `date`, `localdatetime` and `datetime`
  values (or ISO-8601 text through a `:string` header type); spaces around the
  commas of a file list are ignored.
- Remote inputs include presigned S3 URLs (query string kept as given);
  native `s3://` is not read.
