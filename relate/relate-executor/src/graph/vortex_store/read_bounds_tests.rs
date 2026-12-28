//! The store's per-statement read bounds (ADR-1065): a batch's read work is
//! bounded by the row groups it touches, never by the ids it names — one
//! chunk read and one typed group buffer per touched group, one parts
//! snapshot per call and one decoded-cache lock per touched group, and a warm
//! repeated read served from the bounded caches without a decode. The lock,
//! zone, buffer and charge counts are the column source's test-only
//! bookkeeping; the chunk reads are the production `chunk_decodes` the A/B
//! harness reads too, and the row/bucket allocation counts come from the
//! crate's thread-scoped allocation counter.

use relate_core::Value;

use super::tests::{carried_kid, staged_store, table};
use super::VortexStore;
use crate::graph::PropStore;

/// 1000 ids with a `key` column (`id * 3`), sealed into 100-row groups — ten
/// touched groups for a whole-batch read.
fn keys_table() -> (VortexStore, Vec<i64>) {
    let ids: Vec<i64> = (0..1000).collect();
    let key: Vec<Option<Value>> = ids.iter().map(|&id| Some(Value::Int(id * 3))).collect();
    let store = staged_store(1, vec![table(&ids, &[("key", key)], 100)]);
    (store, ids)
}

/// A contiguous batch `slice` (the aggregate / row-fill / projection shape)
/// takes one parts snapshot per call and reads each touched group's decoded
/// typed column once — one typed buffer and one chunk read per group, no
/// per-cell materialization. A scattered selection keeps the per-cell read,
/// so ten ids over ten groups cost the ten groups' locks and cells. A warm
/// repeat of either decodes nothing.
#[test]
fn a_batch_takes_one_snapshot_and_one_lock_per_touched_group() {
    let (store, ids) = keys_table();
    let kid = carried_kid(&store, "key");
    let source = &store.source;

    // The parts snapshot is resolved once per store and thread — the staging
    // itself takes that lock — so a 1000-id read takes no further one.
    let staged = source.test_counts();
    let before = source.test_counts();
    let decodes = store.counters().chunk_decodes;
    let cells = store.counters().decoded_cells;
    store.slice(1, &ids, kid).unwrap().expect("the key column");
    let cold = source.test_counts();
    assert_eq!(
        cold.snapshot_locks, staged.snapshot_locks,
        "a 1000-id read takes no parts snapshot per id"
    );
    assert_eq!(
        cold.typed_buffers - before.typed_buffers,
        10,
        "a contiguous run reads one typed buffer per touched group"
    );
    assert_eq!(
        store.counters().chunk_decodes - decodes,
        10,
        "one chunk read per touched group, never per id"
    );
    assert_eq!(
        store.counters().decoded_cells - cells,
        0,
        "the contiguous run takes its cells from the typed buffer, not per cell"
    );
    assert!(
        cold.cache_locks - before.cache_locks <= 60,
        "the cold typed read takes at most six cache locks per touched group, \
         never per id, got {}",
        cold.cache_locks - before.cache_locks
    );

    // The same ten groups named by one id each are scattered: each group's
    // chunk answers the one cell, and the traffic is bounded by the groups.
    let ten = [0i64, 100, 200, 300, 400, 500, 600, 700, 800, 900];
    let before = source.test_counts();
    let cells = store.counters().decoded_cells;
    store.slice(1, &ten, kid).unwrap().expect("the key column");
    let narrow = source.test_counts();
    assert_eq!(
        narrow.snapshot_locks - before.snapshot_locks,
        0,
        "a warm thread-local snapshot cache takes no lock"
    );
    assert_eq!(
        narrow.cache_locks - before.cache_locks,
        10,
        "ten ids over ten groups cost the ten groups' locks"
    );
    assert_eq!(
        store.counters().decoded_cells - cells,
        10,
        "a scattered selection materializes one cell per id"
    );

    // A warm repeat decodes nothing: every touched group's chunk and typed
    // buffer are resident.
    let before = source.test_counts();
    let decodes = store.counters().chunk_decodes;
    let again = store.slice(1, &ids, kid).unwrap().expect("the key column");
    assert_eq!(again.len(), ids.len());
    let warm = source.test_counts();
    assert_eq!(
        store.counters().chunk_decodes - decodes,
        0,
        "a warm repeated batch read decodes no chunk"
    );
    assert_eq!(
        warm.typed_buffers - before.typed_buffers,
        0,
        "a warm repeated batch read builds no typed buffer"
    );
    assert_eq!(
        (
            warm.cache_locks - before.cache_locks,
            warm.snapshot_locks - before.snapshot_locks,
        ),
        (10, 0),
        "the warm read keeps the groups' lock bound and takes no snapshot"
    );
}

/// The typed gather — the scan projection's shape — builds one typed group
/// buffer per touched group and keeps it in the bounded cache: a warm repeat
/// builds none and decodes no chunk.
#[test]
fn a_typed_gather_builds_one_buffer_per_touched_group_and_none_warm() {
    let (store, ids) = keys_table();
    let kid = carried_kid(&store, "key");
    let source = &store.source;

    let before = source.test_counts();
    let decodes = store.counters().chunk_decodes;
    let columns = store
        .columns(1, &ids, &[kid])
        .unwrap()
        .expect("the typed column");
    assert_eq!(columns.len(), 1);
    let cold = source.test_counts();
    assert_eq!(
        cold.typed_buffers - before.typed_buffers,
        10,
        "one typed buffer per touched group"
    );
    assert_eq!(
        store.counters().chunk_decodes - decodes,
        10,
        "one chunk read per touched group"
    );
    assert_eq!(
        cold.zone_decodes - before.zone_decodes,
        1,
        "the group column's statistics decode once per (part, key)"
    );

    let before = source.test_counts();
    let decodes = store.counters().chunk_decodes;
    store.columns(1, &ids, &[kid]).unwrap().expect("warm");
    let warm = source.test_counts();
    assert_eq!(
        (
            warm.typed_buffers - before.typed_buffers,
            warm.zone_decodes - before.zone_decodes,
            store.counters().chunk_decodes - decodes,
        ),
        (0, 0, 0),
        "a warm repeated gather builds no buffer, decodes no chunk and no zone"
    );
}

/// The charge seam is one gate check per batch, never a ledger move per id or
/// per row: the staged parts' bytes and a cold decode's growth each drain
/// exactly once, every later poll answers zero off the dirty gate, and a
/// gated poll allocates nothing.
#[test]
fn the_charge_drain_is_one_gate_check_per_batch_and_drains_each_growth_once() {
    let (store, ids) = keys_table();
    let kid = carried_kid(&store, "key");
    let source = &store.source;

    // The staged part's compressed chunks are the first pending growth.
    assert!(
        store.take_pending_charge() > 0,
        "the staged part's bytes drain once"
    );
    // The cold read's decoded chunks are the next growth, and the last: the
    // ten groups' chunks stay resident.
    store.slice(1, &ids, kid).unwrap().expect("the key column");
    assert!(
        store.take_pending_charge() > 0,
        "the cold read's decode growth drains once"
    );
    let before = source.test_counts();
    let (_, allocs, _) = crate::test_support::allocations(|| {
        for _ in 0..100 {
            assert_eq!(
                store.take_pending_charge(),
                0,
                "the dirty gate answers zero"
            );
        }
    });
    let after = source.test_counts();
    assert_eq!(
        (
            after.charge_drains - before.charge_drains,
            after.charge_polls - before.charge_polls,
        ),
        (0, 100),
        "an unchanged store drains nothing; each batch's poll is the gate alone"
    );
    assert_eq!(allocs, 0, "a gated charge poll allocates nothing");
}

/// A warm batch's allocations are the seam's own row vectors — two per id —
/// plus a bucket per touched group: a thousand ids over ten groups stay under
/// three allocations per id, and the nine buckets the spread ids add cost a
/// bounded handful, never a buffer sized by the groups' rows.
#[test]
fn a_batch_allocates_two_row_vectors_per_id_and_one_bucket_per_group() {
    let cells: Vec<Option<Value>> = (0..1000).map(|id| Some(Value::Int(id * 3))).collect();
    let (store, ids) = keys_table();
    let kid = carried_kid(&store, "key");
    store
        .slice(1, &ids, kid)
        .unwrap()
        .expect("the spread column");
    let (rows, spread_allocs, spread_bytes) =
        crate::test_support::allocations(|| store.read_rows(1, &ids, &[kid]).unwrap());
    assert!(rows.iter().all(|row| row.served));

    // The same 1000 ids inside one 1000-row group: one bucket.
    let single = staged_store(1, vec![table(&ids, &[("key", cells.clone())], 1000)]);
    let single_kid = carried_kid(&single, "key");
    single
        .slice(1, &ids, single_kid)
        .unwrap()
        .expect("the one group");
    let (_, one_allocs, one_bytes) =
        crate::test_support::allocations(|| single.read_rows(1, &ids, &[single_kid]).unwrap());

    assert!(
        spread_allocs <= ids.len() as u64 * 3 + 200,
        "a warm 1000-id read allocates {spread_allocs} ({spread_bytes} bytes): \
         two row vectors per id plus the buckets"
    );
    assert!(
        one_allocs <= ids.len() as u64 * 2 + 50,
        "the one-group read allocates {one_allocs} ({one_bytes} bytes): two \
         row vectors per id and one bucket"
    );
    assert!(
        spread_allocs - one_allocs <= 200,
        "the nine extra buckets cost {} allocations, never one per id",
        spread_allocs - one_allocs
    );
}
