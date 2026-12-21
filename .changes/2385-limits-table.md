### Notes

- The engine's implementation limits now live in one table,
  `relate-model/src/limits.rs` (ADR-0996), and the existing limit constants
  read it; a code-shape rule keeps new limit constants out of other crates,
  matching `MAX`, `CAP` or `LIMIT` as a word or a `BYTES`/`DEPTH`/`PASSES`
  ending, module-level or associated. No limit, error or public item changes.
