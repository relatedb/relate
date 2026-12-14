//! The equality seek's route contract: the store arm's regression home
//! (a Scan route declines to the caller's one scan, never a scan per
//! list member) and its siblings as they land.

use std::collections::BTreeMap;
use std::sync::Arc;

use relate_core::{PropertyMap, Value};

use super::super::redo::RedoOp;
use super::super::{EqualityValues, Graph};

#[test]
fn a_scan_route_in_list_seek_declines_to_the_callers_one_scan() {
    // The store arm's regression, pinned: a label-less `IN`-list seek
    // over a key no index covers (the Scan route) must decline (`None`)
    // so the caller scans ONCE — the per-value fallback loop would turn
    // it into one full scan per list member, and the pre-store pre-check
    // declined exactly here. No store is attached (the default build's
    // every path); the store arm's consult returns `None` first.
    let g = Graph::default();
    g.begin_write().unwrap();
    let ops: Vec<_> = (0..3)
        .map(|i| RedoOp::CreateNode {
            id: i,
            labels: Arc::new(vec!["P".into()]),
            properties: PropertyMap::share(BTreeMap::from([("k".to_string(), Value::Int(i))])),
        })
        .collect();
    g.apply_redo(ops, 1).unwrap();
    let ts = g.commit_ts();
    let values = vec![Value::Int(0), Value::Int(1), Value::Int(2)];
    assert!(g.lookup_equality_upto(&[], "k", &values, ts, 10).is_none());
}

#[test]
fn an_unaddressable_in_list_answers_empty_without_building_the_pair() {
    let g = Graph::default();
    g.begin_write().unwrap();
    g.create_node(
        vec!["C".into()],
        BTreeMap::from([("k".into(), Value::Int(1))]),
    )
    .unwrap();
    g.commit_write();
    let lid = g.interner.label_id("C").unwrap();
    let kid = g.interner.key_id("k").unwrap();
    let labels = ["C".to_string()];
    let ts = g.commit_ts();
    let empty = EqualityValues::List(Arc::new(Vec::new()));
    let nan = EqualityValues::One(Value::Float(f64::NAN));
    let one = EqualityValues::One(Value::Int(1));
    assert!(g
        .equality_postings_values(&labels, "k", &empty, ts)
        .is_empty());
    assert!(g
        .equality_postings_values(&labels, "k", &nan, ts)
        .is_empty());
    assert!(!g.prop_pair_built((lid, kid)), "no probe, no build");
    assert_eq!(g.equality_postings_values(&labels, "k", &one, ts).len(), 1);
    assert!(g.prop_pair_built((lid, kid)));
}
