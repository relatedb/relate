### Added

- `LOAD CSV` reads `http://` and `https://` URLs when `relate query` is given
  `--load-csv-remote`. Redirects are followed (up to 10 hops), an `https` URL never
  downgrades to `http`, and the 8 MiB source limit binds the decoded body. The flag is
  off by default, is not accepted by `relate serve`, and adds a `load-csv-remote` cargo
  feature (in the `full` and `agent` bundles). Embedding applications opt in with
  `OpenOptions::load_csv_remote`, supplying their own fetcher; the engine takes no
  networking dependency (ADR-0723).

### Changed

- An `http(s)` `LOAD CSV` source now fails with `LOAD CSV remote sources are not enabled`
  instead of the generic `LOAD CSV file unavailable`, and an enabled fetch reports one
  generic reason (`HTTP <status>`, timed out, redirect refused, unreachable, invalid URL,
  credentials in the URL) that never names the URL. Local-file messages are unchanged.
