### Fixed

- `relate serve --help` and the CLI, Bolt and HTTP specs no longer imply the
  hosted Neo4j Browser and Console defaults make a working connection: the
  default `--origin` / `--ws-allow-origin` set only admits those pages'
  Origin, and `serve` has no TLS, so the https-only hosted pages need a
  TLS-terminating proxy in front of `serve`.
