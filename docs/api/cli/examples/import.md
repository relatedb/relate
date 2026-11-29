# Example: build a store from CSV files

Run from any directory (`relate` on `PATH`):

```bash
dir=$(mktemp -d) && cd "$dir"
printf 'id:ID(Person),name,age:int\n1,Ada,36\n2,Bob,41\n' > people.csv
printf ':START_ID(Person),:END_ID(Person)\n1,2\n' > knows.csv

relate import -d ./store --nodes Person=people.csv --relationships KNOWS=knows.csv --pretty
relate -d ./store "MATCH (a:Person)-[:KNOWS]->(b:Person) RETURN a.name, b.name"
```

The first command prints one JSON report (counts per label and type, the
resolved schema, `rejected`, `elapsed_ms`, `peak_rss_bytes`) and exits 0; the
store opens with a clean WAL and a range index on `Person(id)`. The second
returns `Ada` and `Bob`. Running the import again exits **5**, because the
target exists.

Validate without writing (`--check`), keep going past bad rows (`--on-error
skip`), or read over http(s) and from Parquet:

```bash
relate import -d ./s2 --nodes Person=people.csv --check
relate import -d ./s3 --on-error skip \
  --nodes Person=https://example.com/people.parquet \
  --relationships KNOWS=https://example.com/knows.csv
```

Several files per label go in one comma-separated spec or a glob:
`--nodes 'Person=people_*.csv'`.

Remote Parquet with plain column names (a public S3 object over https) is
mapped to header cells inline; only the mapped columns are imported, and the
file's own types are used:

```bash
relate import -d ./so --pretty --nodes 'Tag={tagId:ID(Tag)=Id; name=TagName; uses=Count},http://us-prd-motherduck-open-datasets.s3.us-east-1.amazonaws.com/stackoverflow/parquet/2023-05/tags.parquet'
relate -d ./so "MATCH (t:Tag) RETURN t.name, t.uses ORDER BY t.uses DESC LIMIT 3"
```

The same mapping as a file (`--nodes Tag=tags_map.csv,tags.parquet`):

```
tagId:ID(Tag),name,uses:int
Id,TagName,Count
```

Quote names that hold spaces or separators: `{"id:ID(P)"="the id"; who="full name"}`.
`s3://` URLs are not read. A private object works through a presigned URL
(quote it: it holds `?` and `&`; presigned links expire):

```bash
url=$(aws s3 presign s3://my-bucket/people.parquet --expires-in 3600)
relate import -d ./g --nodes "Person=$url"
```

A full graph from public Parquet, with the column mapping for every file, is in
[the Stack Overflow example](stackoverflow.md).
