//! ADR-0734 point 8 for the mutation-side readers: a delete, the checkpoint
//! GC and the checkpoint's own payload sizing read a restored row's promoted
//! keys through the column source, not the compact record the loader left
//! them out of. Each carries the same rows store-on (promoted key dropped,
//! carried by the attached source) and store-off (promoted key in the compact
//! record), so the answers — the dying postings, the reported tokens and the
//! priced checkpoint payload — must agree.

use std::collections::{BTreeMap, BTreeSet};

use relate_core::Value;

use crate::graph::test_support::token;
use crate::graph::Graph;

use super::test_table::{ints, store_off as off_fixture, store_on as on_fixture};

/// The promoted key the store-on compact records drop.
const PROMOTED: &str = "k";

/// One population row's properties: a unique residual `other` and the
/// promoted `k`.
fn props(i: i64) -> BTreeMap<String, Value> {
    BTreeMap::from([
        ("other".to_string(), Value::Int(i)),
        (PROMOTED.to_string(), Value::Int(i % 16)),
    ])
}

/// The store-off arm, its indexes built.
fn store_off(rows: i64) -> Graph {
    let graph = off_fixture(rows, props);
    graph.rebuild_indexes().unwrap();
    graph
}

/// The store-on arm: the same rows restored, the compact records holding
/// only `other` while the attached source carries `k`.
fn store_on(rows: i64, group_rows: usize) -> Graph {
    let cells: Vec<Option<i64>> = (0..rows).map(|i| Some(i % 16)).collect();
    let graph = on_fixture(rows, group_rows, props, vec![(PROMOTED, ints(cells))], true);
    graph.rebuild_indexes().unwrap();
    graph
}

/// A delete reports the dying version's promoted keys beside its residual
/// ones — the tombstone is the last place the keys exist, so the plan cache
/// must invalidate the promoted key too (ADR-0687).
#[test]
fn delete_reports_a_promoted_keys_token() {
    let g = store_on(64, 16);
    let id = 3;
    g.begin_write().unwrap();
    g.delete_node(id, true).unwrap();

    let changes = g.take_applied_token_changes();
    let tokens: BTreeSet<u32> = changes
        .tokens()
        .expect("a delete reports a token set")
        .iter()
        .copied()
        .collect();
    assert!(
        tokens.contains(&token(&g, PROMOTED)),
        "the tombstone reports the promoted key it dropped"
    );
    assert!(tokens.contains(&token(&g, "other")), "and its residual key");
}

/// The checkpoint GC prunes a dead restored version's promoted-key posting:
/// the pair built from the source must lose the deleted id, never keep it as
/// a stale posting.
#[test]
fn delete_and_gc_prune_a_promoted_keys_posting() {
    let g = store_on(64, 16);
    let id = 3;
    let value = Value::Int(id % 16);
    // Build the lazy equality pair from the streamed source: the promoted
    // value really is posted before the delete.
    assert!(
        g.equality_postings("Item", PROMOTED, &value)
            .unwrap()
            .contains(&id),
        "the promoted key is posted before the delete"
    );

    g.begin_write().unwrap();
    g.delete_node(id, true).unwrap();
    g.commit_write();
    g.gc_versions().unwrap();

    assert!(
        !g.equality_postings("Item", PROMOTED, &value)
            .unwrap()
            .contains(&id),
        "the dead restored version's promoted posting is pruned"
    );
}

/// The checkpoint payload the writer prices a restored row at includes the
/// promoted keys the source holds — the same size the store-off row with them
/// in its compact record measures.
#[test]
fn checkpoint_sizing_matches_store_off() {
    let rows = 64;
    let off = store_off(rows);
    let on = store_on(rows, 16);
    let off_ts = off.commit_ts();
    let on_ts = on.commit_ts();
    for id in 0..rows {
        let size_off = off
            .node_checkpoint_bytes(id, off_ts)
            .unwrap()
            .expect("a visible store-off row");
        let size_on = on
            .node_checkpoint_bytes(id, on_ts)
            .unwrap()
            .expect("a visible store-on row");
        assert_eq!(
            size_on, size_off,
            "node {id} is priced the same store-on and store-off"
        );
    }
}
