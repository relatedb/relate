### Notes

- CI gate policy (ADR-0831): the loadtest and query-latency compare lanes
  demote cross-CPU wall-clock breaches (ops/s, p99, latency p50) to
  warnings when the run's `cpu_model` differs from the frozen envelope's —
  the runner pool rotates EPYC SKUs under the one class label (2.2×
  ops/s spread on identical code). Correctness rows (errors, answers,
  db_hits, logical bytes, RSS) keep gating; the comparator default stays
  fail-closed.
