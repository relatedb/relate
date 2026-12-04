### Added

- `--load-csv-max-bytes SIZE` on the query session and `RELATE_LOAD_CSV_MAX_BYTES` everywhere: the per-file `LOAD CSV` byte cap (default 8 MiB, ADR-0081) is now raisable from the CLI and the environment, 1 byte through 64 MiB — previously only `OpenOptions.load_csv_max_bytes` could raise it, so a 9 MiB CSV could not be loaded except by splitting it.

### Changed

- The over-limit refusal names the configured cap and the ways past it — `LOAD CSV file exceeds byte limit: the per-file cap is 8 MiB (8388608 bytes); split the file, raise it with --load-csv-max-bytes or RELATE_LOAD_CSV_MAX_BYTES (up to 64 MiB), or build a new store with relate import` — instead of stopping at `LOAD CSV file exceeds byte limit`.
- An out-of-range `OpenOptions.load_csv_max_bytes` fails the open naming the field (`invalid load_csv_max_bytes: must be between 1 and 67108864 bytes (64 MiB)`); a bad CSV root keeps the generic `LOAD CSV invalid configuration`.
