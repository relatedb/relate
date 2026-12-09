### Notes

- The checkpoint writes its planned Parquet shard files on a bounded worker pool (at most 8 threads; ADR-0844), and `GraphExport` now requires `Sync`. On a 5.4M-node Stack Overflow subset `relate import` drops from about 21 s to about 10 s wall time; peak memory rises by roughly 13%.
