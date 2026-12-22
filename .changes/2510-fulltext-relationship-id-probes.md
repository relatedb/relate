### Changed

- A full-text `SEARCH` over a relationship index restricted to known ids — an
  inner `WHERE id(r) IN $ids` or a pre-bound relationship — now reads only
  those relationships' postings instead of every posting of the query's
  terms. The relationship population is ordered by id when the corpus is
  built, so the probe applies to every relationship index. Answers, order and
  scores are unchanged.
