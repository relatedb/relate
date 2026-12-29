### Changed

- A `MATCH` feed ordered `ORDER BY r.ts DESC, id(r) DESC` with a `LIMIT`
  (and optional `SKIP`) now walks only the page's relationships instead of
  the whole adjacency: the explicit descending-id tie-break is the typed
  chunk's stored order. Answers are unchanged; an ascending-id tie, a
  foreign `id()`, or a shadowed relationship still sorts in full.
