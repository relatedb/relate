# PROFILE vector-scan path example

Run with `cargo run -p relate --example profile_vector_scan`.

A vector `SEARCH` is answered by one of three paths (ADR-0705, ADR-0424):
the packed `f32` matrix, the `Value` sweep the matrix declines to — on a
view with uncommitted writes, a relationship or multi-label index, or a
vector the matrix cannot pack exactly — or the binary companion, which
prunes by estimated score and reranks the survivors exactly (opt-in; the
example does not enable it). The matrix and the sweep return identical
answers. `PROFILE` reports which one served: `ClauseMetrics::vector_scan` is
a `VectorScanCounters { matrix, value_scan, companion }` counting the scans
the clause ran by serving path.

The example profiles one `SEARCH` over a committed `FLOAT32` store (one
`matrix` scan), then the same statement inside a transaction holding an
unrelated uncommitted write (one `value_scan`, the same rows). On the
machine-native wire form the group is `VectorScanMatrix`,
`VectorScanValue` and `VectorScanCompanion`, presence-only and emitted
together — a zero names the paths that did not serve — and a statement with no vector scan carries
neither (pinned by `relate/relate/tests/integration/vector_profile_path.rs`).
