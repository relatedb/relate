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

use super::row_group::{retained_probe_bound, retained_probes, take_probe_builds};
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
/// per-cell materialization. A scattered selection keeps the per-cell read:
/// each touched group's block reader decodes once (the typed read no longer
/// warms it — one representation per group), so ten ids over ten groups cost
/// the ten groups' locks and cells, never per id. A warm repeat of either
/// decodes nothing.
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
    assert!(
        narrow.cache_locks - before.cache_locks <= 40,
        "ten ids over ten groups cost the ten groups' locks, never per id, got {}",
        narrow.cache_locks - before.cache_locks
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

/// A store of 1000 rows carrying three keys (`key`, `grp` and a string
/// `tag`), sealed into `group_rows`-row groups — the whole-node probe's part
/// shape.
fn whole_node_store(group_rows: usize) -> VortexStore {
    let ids: Vec<i64> = (0..1000).collect();
    let key: Vec<Option<Value>> = ids.iter().map(|&id| Some(Value::Int(id * 3))).collect();
    let grp: Vec<Option<Value>> = ids.iter().map(|&id| Some(Value::Int(id % 4))).collect();
    let tag: Vec<Option<Value>> = ids
        .iter()
        .map(|&id| {
            Some(Value::String(std::sync::Arc::from(
                format!("item-{id}").as_str(),
            )))
        })
        .collect();
    staged_store(
        1,
        vec![table(
            &ids,
            &[("key", key), ("grp", grp), ("tag", tag)],
            group_rows,
        )],
    )
}

/// The whole-node single-row read (the `properties(n)` point shape) costs one
/// cell and one leaf chunk per carried key — never the group's row count —
/// with no bucket map and no per-key column vectors, and a warm repeat is
/// served from the bounded caches: no chunk decode, the three carried cells
/// alone materialized, and no retained byte added however many times it
/// repeats.
#[test]
fn a_single_row_whole_node_read_costs_its_keys_not_the_groups_rows() {
    let store = whole_node_store(1000);
    let source = &store.source;
    let before = store.counters();
    let typed = source.test_counts().typed_buffers;
    let (maps, allocs, bytes) =
        crate::test_support::allocations(|| store.node_maps(1, &[500]).unwrap());
    let maps = maps.expect("the base snapshot answers the whole-node batch");
    let map = maps[0].as_ref().expect("the row is held");
    assert_eq!(map.len(), 3, "the carried keys, nothing else");
    assert_eq!(
        store.counters().decoded_cells - before.decoded_cells,
        3,
        "one cell per carried key"
    );
    assert_eq!(
        store.counters().chunk_decodes - before.chunk_decodes,
        3,
        "one leaf chunk per carried key, never the group's rows"
    );
    assert_eq!(
        source.test_counts().typed_buffers,
        typed,
        "the single-row read builds no typed group column"
    );
    assert_eq!(
        store.counters().cursor_cells,
        before.cursor_cells,
        "the whole-node read is not a point read"
    );
    assert!(
        allocs <= 105,
        "a single-row whole-node read allocates {allocs} ({bytes} bytes): the \
         three cells, their carried names, one map, and the retained probes \
         (the earlier bucket path measured 111)"
    );

    // Two warm reads of the same group allocate the same, whatever id they
    // name: the read's allocations follow the carried keys, not the store's
    // row count.
    let (_, first, _) = crate::test_support::allocations(|| store.node_maps(1, &[500]).unwrap());
    let (maps, second, _) =
        crate::test_support::allocations(|| store.node_maps(1, &[501]).unwrap());
    assert_eq!(
        maps.expect("the warm snapshot answers")[0]
            .as_ref()
            .expect("the row is held")
            .len(),
        3,
        "the warm read answers the same carried keys"
    );
    assert_eq!(
        first, second,
        "two warm reads of one group allocate the same"
    );

    // A warm repeat decodes nothing and grows no cache.
    let retained = store.retained_bytes();
    let decodes = store.counters().chunk_decodes;
    let cells = store.counters().decoded_cells;
    for _ in 0..100 {
        store
            .node_maps(1, &[500])
            .unwrap()
            .expect("the warm repeat");
    }
    assert_eq!(
        store.counters().chunk_decodes - decodes,
        0,
        "a warm repeated whole-node read decodes no chunk"
    );
    assert_eq!(
        store.counters().decoded_cells - cells,
        300,
        "the warm repeat materializes the three carried cells alone"
    );
    assert_eq!(
        store.retained_bytes(),
        retained,
        "repeated reads grow no cache: resident bytes are independent of the \
         number of reads"
    );
}

/// A group the block reader does not answer (its `tag` chunk is not one
/// serialized array) falls back to the group's decoded typed column, built
/// once per (group, key) and cached: the first read pays one typed buffer per
/// such key, every later read of the group builds none and decodes no chunk.
/// The two int keys keep their leaf chunks.
#[test]
fn a_single_row_whole_node_read_of_an_unblocked_group_builds_one_typed_buffer() {
    let store = whole_node_store(100);
    let source = &store.source;
    let before = source.test_counts();
    let (maps, _, _) = crate::test_support::allocations(|| store.node_maps(1, &[500]).unwrap());
    let maps = maps.expect("the base snapshot answers the whole-node batch");
    assert_eq!(maps[0].as_ref().expect("the row is held").len(), 3);
    assert_eq!(
        source.test_counts().typed_buffers - before.typed_buffers,
        1,
        "the unblocked tag chunk builds its group's typed column once"
    );

    let before = source.test_counts();
    let decodes = store.counters().chunk_decodes;
    store
        .node_maps(1, &[501])
        .unwrap()
        .expect("the same group's other row");
    assert_eq!(
        (
            source.test_counts().typed_buffers - before.typed_buffers,
            store.counters().chunk_decodes - decodes,
        ),
        (0, 0),
        "a later read of the same group builds no buffer and decodes no chunk"
    );
}

/// A small contiguous whole-node batch inside one group takes the group's
/// typed column — the shared contiguous-run policy ([`super::column_source`]'s
/// `contiguous`) the scan gather and the pushed fold read alike, so the group
/// is decoded once and later reads are free. The counts name the class's
/// structural bound: three named rows build one typed buffer per carried key
/// (the group's rows), and a warm repeat builds none — the per-class bar the
/// owner decides between this amortised group decode and a per-cell read.
#[test]
fn a_small_contiguous_whole_node_batch_takes_the_group_typed_column() {
    let store = whole_node_store(1000);
    let source = &store.source;
    let before = source.test_counts();
    let cells = store.counters().decoded_cells;
    let maps = store
        .node_maps(1, &[500, 501, 502])
        .unwrap()
        .expect("the base snapshot answers the whole-node batch");
    assert_eq!(maps.len(), 3);
    assert!(maps
        .iter()
        .all(|map| map.as_ref().is_some_and(|map| map.len() == 3)));
    assert_eq!(
        source.test_counts().typed_buffers - before.typed_buffers,
        3,
        "one typed group column per carried key for the contiguous run"
    );
    assert_eq!(
        store.counters().decoded_cells - cells,
        0,
        "the run's cells come from the typed buffers, not per-cell probes"
    );

    let before = source.test_counts();
    store
        .node_maps(1, &[500, 501, 502])
        .unwrap()
        .expect("the warm repeat");
    assert_eq!(
        (
            source.test_counts().typed_buffers - before.typed_buffers,
            source.test_counts().zone_decodes - before.zone_decodes,
        ),
        (0, 0),
        "a warm repeat builds no buffer and decodes no zone"
    );
}

/// One retained scalar probe serves every read of its chunk: a cold
/// single-row whole-node read builds one probe per carried key, and a hundred
/// warm repeats of the same group build none — the probe keeps the leaf
/// chunk's decode state, so the per-call decode the old per-call probe paid
/// is gone. The retained set stays bounded by the carried keys.
#[test]
fn a_repeated_single_row_read_reuses_one_scalar_probe_per_key() {
    let store = whole_node_store(1000);
    let _ = take_probe_builds();
    store.node_maps(1, &[500]).unwrap().expect("cold");
    assert_eq!(
        take_probe_builds(),
        3,
        "one retained probe per carried key on the cold read"
    );
    assert_eq!(
        retained_probes(),
        3,
        "the retained set is the carried keys, bounded"
    );
    let _ = take_probe_builds();
    let _ = crate::graph::vortex_store::compat::take_block_ons();
    for id in 500..600 {
        store
            .node_maps(1, &[id])
            .unwrap()
            .expect("the same group's warm reads");
    }
    assert_eq!(
        take_probe_builds(),
        0,
        "a hundred warm reads of the same group build no probe"
    );
    assert_eq!(
        crate::graph::vortex_store::compat::take_block_ons(),
        0,
        "a warm read drives the store runtime for no chunk"
    );
    assert_eq!(
        retained_probes(),
        3,
        "the retained set does not grow with the reads"
    );
}

/// The scattered named-row batch reads through the same retained probes: a
/// three-row read of three keys builds three probes, and repeating it builds
/// none, so a repeated batch statement re-decodes no chunk state.
#[test]
fn a_repeated_scattered_batch_reuses_its_scalar_probes() {
    let store = whole_node_store(1000);
    let ids = [500, 502, 504];
    let _ = take_probe_builds();
    store.node_maps(1, &ids).unwrap().expect("cold batch");
    assert_eq!(
        take_probe_builds(),
        3,
        "one retained probe per carried key on the cold batch"
    );
    let _ = take_probe_builds();
    let cells = store.counters().decoded_cells;
    store.node_maps(1, &ids).unwrap().expect("the warm batch");
    assert_eq!(take_probe_builds(), 0, "the repeated batch builds no probe");
    assert_eq!(
        store.counters().decoded_cells - cells,
        9,
        "the repeated batch materializes its nine named cells alone"
    );
}

/// The compatibility seam's per-call cost is one runtime drive per cold leaf
/// chunk read and none from the retained probe: a cold single-row whole-node
/// read drives the runtime once per carried key, and a warm repeat drives it
/// zero times — the counted seam cost the cell counters cannot see.
#[test]
fn a_cold_single_row_read_drives_the_store_runtime_once_per_leaf_chunk() {
    let store = whole_node_store(1000);
    let _ = crate::graph::vortex_store::compat::take_block_ons();
    store.node_maps(1, &[500]).unwrap().expect("cold");
    assert_eq!(
        crate::graph::vortex_store::compat::take_block_ons(),
        3,
        "one runtime drive per cold leaf chunk read"
    );
    store.node_maps(1, &[500]).unwrap().expect("warm");
    assert_eq!(
        crate::graph::vortex_store::compat::take_block_ons(),
        0,
        "the retained probe's warm read drives the runtime for no chunk"
    );
}

/// The retained probe set never follows the number of chunks a thread reads:
/// ten groups of three keys leave at most the bound retained, so a workload
/// that walks every group pays the decode once per chunk and keeps one
/// bounded set of decode states per thread.
#[test]
fn the_retained_probe_set_is_bounded_across_groups() {
    let store = whole_node_store(100);
    for group in 0..10i64 {
        for offset in [1i64, 2, 3] {
            store
                .node_maps(1, &[group * 100 + offset])
                .unwrap()
                .expect("every group answers");
        }
    }
    assert!(
        retained_probes() <= retained_probe_bound(),
        "the retained probe set is bounded, got {}",
        retained_probes()
    );
}
