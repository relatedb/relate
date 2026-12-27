### Notes

- The weekly process metrics count a skipped CI job under its label again: since ADR-1050 a skipped job's check-run name is its unevaluated rename expression, and `scripts/process_metrics.py` had grouped all of them under one bogus key. `job_label()` reads the label out of the expression, and a name expression it cannot parse is counted under one explicit key.
