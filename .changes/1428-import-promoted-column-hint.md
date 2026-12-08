### Notes
- `relate import` hands the checkpoint writer its own per-bucket property-key statistics (ADR-0802), so the writer skips its schema decode pass: a 5.4M-node import uses about 20% less CPU time with an identical store. Other graphs, including the live engine, are unchanged.
