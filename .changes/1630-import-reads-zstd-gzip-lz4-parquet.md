### Added

- `relate import` reads zstd, gzip and lz4 compressed Parquet files, as well as snappy and uncompressed. Files written by polars (zstd by default) previously failed at the first read. The release binary grows by about 0.6 MB (ADR-0868).
