use std::collections::BTreeMap;

use relate_core::RelId;
use relate_names::RelTypeId;

use super::*;
use crate::adjacency::SealedArena;

fn assert_same_ids(
    walk_ref: impl FnOnce(&mut dyn FnMut(Hop)),
    walk_got: impl FnOnce(&mut dyn FnMut(RelId)),
    label: &str,
) -> usize {
    let mut expected = Vec::new();
    walk_ref(&mut |h| expected.push(h.id));
    let mut actual = Vec::new();
    walk_got(&mut |id| actual.push(id));
    assert_eq!(actual, expected, "{label}");
    actual.len()
}

/// Zero-allocation streaming hop-id walks match the materializing hop walks
/// across sealed-only (ts-skipping), sealed+delta merges, multi-block chunks
/// (>128 hops), mixed absent/present `ts`, and versioned tombstones.
#[test]
fn streaming_hop_id_walk_matches_for_each_hop_with_delta_and_tombstones() {
    const NODE: relate_core::NodeId = 1;
    const MULTI_BLOCK_HOPS: usize = 140;
    const SEALED_ONLY_HOPS: usize = 40;
    const DELTA_HOPS: [(RelId, Option<i64>); 4] = [
        (500, None),
        (501, Some(10_000)),
        (502, Some(9_800)),
        (503, Some(1)),
    ];
    const TOMBSTONE_TS: u64 = 10;

    let tid_a = RelTypeId::from_raw(1);
    let tid_b = RelTypeId::from_raw(2);
    let arena = SealedArena::default();
    let region = arena.region_or_default(NODE);
    let mut adj = TypedAdj::default();

    for i in 0..MULTI_BLOCK_HOPS as i64 {
        let ts = if i % 5 != 0 {
            Some(10_000 - i * 3)
        } else {
            None
        };
        adj.insert(tid_a, i + 1, ts);
    }
    for i in 0..SEALED_ONLY_HOPS as i64 {
        adj.insert(tid_b, 1_000 + i, Some(500 - i));
    }
    assert!(fold(&mut adj, region, 0), "both chunks must seal");

    // Tombstone first hop, middle of the first packed ID_BLOCK, and last hop
    // of type A, and insert live delta hops into type A while leaving type B
    // sealed-only.
    let victims = [
        1,
        (crate::adjacency::codec::ID_BLOCK / 2) as RelId,
        MULTI_BLOCK_HOPS as RelId,
    ];
    for rid in victims {
        region.tombstone_deleted(tid_a, rid, TOMBSTONE_TS, Supersede::Deleted);
    }
    for (rid, ts) in DELTA_HOPS {
        adj.insert(tid_a, rid, ts);
    }

    let guard = arena.read_guard();
    assert_eq!(guard.chunk_len(NODE, tid_a), MULTI_BLOCK_HOPS);
    assert_eq!(guard.chunk_len(NODE, tid_b), SEALED_ONLY_HOPS);
    assert_eq!(
        adj.delta_len(tid_a),
        DELTA_HOPS.len(),
        "type A must merge sealed+delta"
    );
    assert_eq!(adj.delta_len(tid_b), 0, "type B must hit sealed-only path");

    let mut counts_by_type: BTreeMap<RelTypeId, Vec<usize>> = BTreeMap::new();
    for ts in [TOMBSTONE_TS - 1, TOMBSTONE_TS, TOMBSTONE_TS + 1] {
        assert_same_ids(
            |emit| adj.for_each_hop_with_arena(&guard, NODE, ts, emit),
            |emit| adj.for_each_hop_id_with_arena(&guard, NODE, ts, emit),
            &format!("untyped mismatch at ts={ts}"),
        );
        for tid in [tid_a, tid_b] {
            let count = assert_same_ids(
                |emit| adj.for_each_hop_of_with_arena(&guard, NODE, tid, ts, emit),
                |emit| adj.for_each_hop_id_of_with_arena(&guard, NODE, tid, ts, emit),
                &format!("typed mismatch for {tid:?} at ts={ts}"),
            );
            counts_by_type.entry(tid).or_default().push(count);
        }
    }
    let total_a = MULTI_BLOCK_HOPS + DELTA_HOPS.len();
    assert_eq!(
        counts_by_type[&tid_a],
        vec![total_a, total_a - victims.len(), total_a - victims.len()],
        "tombstones must hide deleted sealed hops at and after TOMBSTONE_TS"
    );
    assert_eq!(
        counts_by_type[&tid_b],
        vec![SEALED_ONLY_HOPS, SEALED_ONLY_HOPS, SEALED_ONLY_HOPS]
    );
}
