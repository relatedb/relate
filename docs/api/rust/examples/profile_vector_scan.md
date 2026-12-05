# PROFILE vector-scan path example

Run with `cargo run -p relate --example profile_vector_scan`.

A vector `SEARCH` is answered by one of two paths (ADR-0424): the binary
companion (on by default for a BINARY-quantized index, and never for a
NONE or SCALAR one), which prunes by estimated score and reranks the
survivors exactly; or the exact `Value` sweep it declines to — on a view
with uncommitted writes, a relationship or multi-label index, or a vector
the companion cannot code. Every returned score is exact, and the closing
pass rescored every row whose upper bound reaches the top-k window, so the
id set is the exact top-k up to the estimator's stated error. `PROFILE`
reports which one served: `ClauseMetrics::vector_scan` is a
`VectorScanCounters { value_scan, companion }` counting the scans the
clause ran by serving path. (The packed `f32` matrix this group once
counted as a third path was deleted, ADR-0786.)

The example searches a BINARY-quantized index so it shows the companion
(one `companion` scan), then the same statement inside a transaction
holding an unrelated uncommitted write (one `value_scan`, the same rows),
then a `NONE`-quantized index, which always takes the exact `Value` sweep;
`RELATE_VECTOR_COMPANION=off` sends a BINARY index there too. On the
machine-native wire form the group is `VectorScanValue` and
`VectorScanCompanion`, presence-only and emitted together — a zero names
the path that did not serve — and a statement with no vector scan carries
neither (pinned by `relate/relate/tests/integration/vector_profile_path.rs`).
