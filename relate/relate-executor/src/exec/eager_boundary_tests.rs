//! The eager clause boundary's visibility set (ADR-0793). One batch is
//! `BATCH_ROWS` rows, so every wrap statement below drives `N` rows
//! past a batch split, and every MERGE key wraps the whole input
//! (`x % N + 1`): the last row of batch 1 reads a key only batch 2
//! writes.

use super::batch_tail::BATCH_ROWS;
use super::test_support::{batches_ledger, count_of, exec_autocommit};
use crate::graph::Graph;
use crate::test_support::assert_pool_refusal;

/// Every wrap statement's driving length: two rows past the batch
/// bound, so the first batch ends before the keys its tail reads.
const N: usize = BATCH_ROWS + 2;

/// The streamed pins' driving length: sixteen batches, so a drain would
/// hold more than either pin's pool where the stream holds one batch.
const STREAMED_ROWS: usize = 16 * BATCH_ROWS;

/// The reported repro: the MERGE's batch-1 reach into CREATE's pending
/// batch 2 created a duplicate — `N + 1` nodes for `N` distinct keys,
/// and under a composite NODE KEY a constraint failure. The boundary
/// lands every CREATE batch first: one node per key, no failure.
#[test]
fn the_reported_create_then_merge_repro_yields_one_node_per_key() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "CREATE CONSTRAINT r_key FOR (n:R) REQUIRE (n.x, n.y) IS NODE KEY",
    )
    .unwrap();
    exec_autocommit(
        &g,
        &format!(
            "UNWIND range(1, {N}) AS x CREATE (:R {{x: x, y: 'k'}}) \
             MERGE (:R {{x: x % {N} + 1, y: 'k'}})"
        ),
    )
    .unwrap();
    assert_eq!(
        count_of(&exec_autocommit(&g, "MATCH (n:R) RETURN count(*) AS c").unwrap()),
        N as i64
    );
}

/// A row-mapping `WITH` between the write and the reader: the pass
/// projection streams as a mapped batch source over the write barrier,
/// so the boundary's predicate must see through the mapping layer —
/// a `WITH` that hides the barrier's pending writes would reintroduce
/// the exact divergence this suite pins (a duplicate boundary key
/// where the eager answer has none).
#[test]
fn a_row_mapping_with_between_write_and_reader_still_drains() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        &format!(
            "UNWIND range(1, {N}) AS x CREATE (:M {{x: x}}) \
             WITH x AS y MERGE (:M {{x: y % {N} + 1}})"
        ),
    )
    .unwrap();
    assert_eq!(
        count_of(&exec_autocommit(&g, "MATCH (n:M) RETURN count(*) AS c").unwrap()),
        N as i64
    );
}

/// MERGE-then-MERGE: the node count self-heals through match-first,
/// but the `ON CREATE SET` effects diverge — the second MERGE's batch 1
/// reaches into the first's pending batch 2, creates that node itself,
/// and the first MERGE's row for it then matches instead of creating,
/// so its `ON CREATE SET` never fires. Eager, the first MERGE's
/// effects cover every node and the second's `ON CREATE SET` never
/// fires at all.
#[test]
fn merge_then_merge_on_create_effects_land_in_the_eager_order() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        &format!(
            "UNWIND range(1, {N}) AS x \
             MERGE (a:L {{x: x}}) ON CREATE SET a.a = 1 \
             MERGE (b:L {{x: x % {N} + 1}}) ON CREATE SET b.b = 1"
        ),
    )
    .unwrap();
    assert_eq!(
        count_of(&exec_autocommit(&g, "MATCH (n:L) RETURN count(*) AS c").unwrap()),
        N as i64
    );
    assert_eq!(
        count_of(&exec_autocommit(&g, "MATCH (n:L {a: 1}) RETURN count(*) AS c").unwrap()),
        N as i64
    );
    assert_eq!(
        count_of(&exec_autocommit(&g, "MATCH (n:L {b: 1}) RETURN count(*) AS c").unwrap()),
        0
    );
}

/// SET-then-MERGE: the MERGE matched a property the SET had not
/// settled when its batch 1 ran — it created its own node for the key,
/// and the SET's batch 2 then settled the same key on the original
/// node. Eager, the settled property matches exactly one node.
#[test]
fn set_then_merge_matches_the_settled_property() {
    let g = Graph::default();
    let last = N - 1;
    exec_autocommit(
        &g,
        &format!(
            "UNWIND range(1, {N}) AS x CREATE (n:S {{x: x}}) SET n.k = x \
             MERGE (:S {{k: {last}}})"
        ),
    )
    .unwrap();
    assert_eq!(
        count_of(&exec_autocommit(&g, "MATCH (n:S) RETURN count(*) AS c").unwrap()),
        N as i64
    );
    assert_eq!(
        count_of(
            &exec_autocommit(
                &g,
                &format!("MATCH (n:S {{k: {last}}}) RETURN count(*) AS c")
            )
            .unwrap()
        ),
        1
    );
}

/// A FOREACH body's reader: the body MERGE read nodes the outer CREATE
/// had not written when the FOREACH's batch 1 ran. The boundary's walk
/// descends FOREACH bodies, so the CREATE settles first and the body's
/// MERGE matches instead of creating.
#[test]
fn a_foreach_body_reader_sees_the_whole_create() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        &format!(
            "UNWIND range(1, {N}) AS x CREATE (:F {{x: x}}) \
             FOREACH (_ IN [1] | MERGE (:F {{x: x % {N} + 1}}))"
        ),
    )
    .unwrap();
    assert_eq!(
        count_of(&exec_autocommit(&g, "MATCH (n:F) RETURN count(*) AS c").unwrap()),
        N as i64
    );
}

/// A pass projection's graph-reading item: the COUNT subquery evaluates
/// per row as the projection streams, so without the boundary the rows
/// of batch 1 counted only batch 1's writes. Eager, every row counts
/// the whole CREATE — the min is the full population above the cut.
#[test]
fn a_pass_projection_count_subquery_sees_the_whole_create() {
    let g = Graph::default();
    let cut = BATCH_ROWS / 2;
    let result = exec_autocommit(
        &g,
        &format!(
            "UNWIND range(1, {N}) AS x CREATE (:L {{x: x}}) \
             WITH count {{ MATCH (l:L) WHERE l.x > {cut} RETURN l }} AS c \
             RETURN min(c) AS m"
        ),
    )
    .unwrap();
    assert_eq!(count_of(&result), (N - cut) as i64);
}

/// The control: a MATCH after a write clause already drained its input
/// inside its own arm, so the boundary is behavior-neutral for it —
/// every CREATE node is visible, the full cross product.
#[test]
fn a_match_after_a_write_clause_sees_every_node() {
    let g = Graph::default();
    let result = exec_autocommit(
        &g,
        &format!(
            "UNWIND range(1, {N}) AS x CREATE (:M {{x: x}}) \
             MATCH (m:M) RETURN count(*) AS c"
        ),
    )
    .unwrap();
    assert_eq!(count_of(&result), (N * N) as i64);
}

/// The streaming non-regression: a reader over a stream with no pending
/// writes keeps streaming — the UNWIND feed into MERGE is a plain
/// produced sequence, so the boundary never drains it and the whole
/// sixteen-batch input answers under a six-batch pool, one MERGE write
/// landing (the constant key matches from row 2). A drain here would
/// hold all sixteen batches and refuse.
#[test]
fn a_reader_over_a_stream_with_no_pending_writes_still_streams() {
    let mut ledger = batches_ledger(6, 1);
    let guard = relate_core::tokens::LedgerGuard::install(&mut ledger);
    let g = Graph::default();
    let result = exec_autocommit(
        &g,
        &format!("UNWIND range(1, {STREAMED_ROWS}) AS i MERGE (:M {{i: 0}}) RETURN count(*) AS c"),
    )
    .unwrap();
    drop(guard);
    assert_eq!(count_of(&result), STREAMED_ROWS as i64);
}

/// The eager drain is a declared, charged breaker: a reader over
/// pending writes larger than the workspace pool refuses with the typed
/// resource-limit error — the drain's retained container bills every
/// row it holds, never a silent hold past the cap. The writer's one
/// constant-key MERGE keeps the writes' own charge out of the picture,
/// so the refusal reads the drain alone; the same statement streams on
/// main, where no boundary drains.
#[test]
fn a_reader_over_pending_writes_refuses_past_the_pool() {
    let mut ledger = batches_ledger(10, 1);
    let guard = relate_core::tokens::LedgerGuard::install(&mut ledger);
    let g = Graph::default();
    let error = exec_autocommit(
        &g,
        &format!(
            "UNWIND range(1, {STREAMED_ROWS}) AS x MERGE (:M {{x: 0}}) \
             MERGE (:M2 {{y: 0}}) RETURN count(*) AS c"
        ),
    )
    .err()
    .expect("the eager drain must refuse past the pool");
    drop(guard);
    assert_pool_refusal(error);
}
