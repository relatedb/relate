### Fixed

- `EXISTS { … }` / `COUNT { … }` bodies ending in a FINISH-equivalent query
  (a final `NEXT` stage or a `WHEN` arm concluding without `RETURN`) and
  UNIONs mixing a void-call arm with other RETURN-omitting arms are now
  rejected at compile time, as in the reference engine; `SHOW DATABASES` /
  `SHOW CURRENT USER` inside any nested body is the 51N28 off-system
  rejection.
