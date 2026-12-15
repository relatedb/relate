### Fixed

- A fulltext `prefix*` query reads only the terms that share the prefix: the
  index keeps a sorted term directory, built on the first prefix query, so an
  autocomplete lookup no longer scans the whole vocabulary. Hits and scores
  are unchanged. (#1971)
