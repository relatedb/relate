### Fixed

- A property named by a vector index is no longer written into a markdown
  note's frontmatter; it lives in the sidecar embeddings map as ADR-0406
  specifies, so vaults with embeddings stay readable and re-embedding no
  longer rewrites every note.
