### Notes

- The graph-examples nightly differential no longer buffers an abandoned reference answer without bound (one dataset reached 16 GB and the runner shut the job down on most nights): reference answers are held under a 256 MiB budget, a timebox stops the worker, the terminate call that never worked is fixed, and the run fails on repeated failed terminations or when inconclusive statements exceed 10% of those that reached the reference.
