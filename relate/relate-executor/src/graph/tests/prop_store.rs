//! The property-store seam: the default store answers point reads through the
//! trait, the batch-first seam surfaces a store's read error instead of
//! falling back, and the whole-node batch read merges the store's carried
//! cells over the compact records.

use std::collections::BTreeMap;
use std::sync::Arc;

use relate_core::{NodeId, Value};

use super::super::{Graph, PropStore, ViewScratch};
use crate::exec::test_support::exec_cypher_on;
use crate::overlay::ExecGraph;

use crate::graph::test_support::TestStore;

/// A store that answers the accounting oracle and panics on every read or
/// drain: `structure_bytes` must price the tier by `retained_bytes` alone,
/// once — a per-row read there would put a store walk inside the recount.
#[derive(Debug)]
struct AccountingOnlyStore {
    retained: u64,
}

impl PropStore for AccountingOnlyStore {
    fn read_rows(
        &self,
        _ts: u64,
        _ids: &[NodeId],
        _kids: &[relate_names::PropKeyId],
    ) -> relate_core::Result<Vec<super::super::RowRead>> {
        panic!("the accounting oracle read a store row");
    }

    fn columns(
        &self,
        _ts: u64,
        _ids: &[NodeId],
        _kids: &[relate_names::PropKeyId],
    ) -> relate_core::Result<Option<Vec<crate::exec::chunk::Column>>> {
        panic!("the accounting oracle decoded store columns");
    }

    fn slice(
        &self,
        _ts: u64,
        _ids: &[NodeId],
        _kid: relate_names::PropKeyId,
    ) -> relate_core::Result<Option<crate::exec::chunk::Column>> {
        panic!("the accounting oracle decoded a store column");
    }

    fn labels(
        &self,
        _ts: u64,
        _ids: &[NodeId],
    ) -> relate_core::Result<Option<crate::exec::chunk::Column>> {
        panic!("the accounting oracle read the label column");
    }

    fn filter(
        &self,
        _ts: u64,
        _ids: &[NodeId],
        _pred: &crate::eval::bytecode::NodeBytecode,
        _consts: &[Value],
        _mask: &mut crate::eval::bytecode::SelectionMask,
    ) -> relate_core::Result<bool> {
        panic!("the accounting oracle ran a pushed filter");
    }

    fn fold(
        &self,
        _ts: u64,
        _ids: &[NodeId],
        _mask: &[u64],
        _pred: Option<(&crate::eval::bytecode::NodeBytecode, &[Value])>,
        _key: super::super::GroupKeySource<'_>,
        _aggs: &[super::super::PushedAgg],
        _sink: &mut crate::exec::TableStorage,
    ) -> relate_core::Result<bool> {
        panic!("the accounting oracle ran a pushed fold");
    }

    fn carries(&self, _kid: relate_names::PropKeyId) -> bool {
        false
    }

    fn serves_at(&self, _ts: u64) -> bool {
        true
    }

    fn keys(&self) -> Vec<relate_names::PropKeyId> {
        Vec::new()
    }

    fn on_publication(&self, _ts: u64, _rows: &[super::super::PublishedRow]) {}

    fn retained_bytes(&self) -> u64 {
        self.retained
    }

    fn take_pending_charge(&self) -> i64 {
        panic!("the accounting oracle drained the store's charge");
    }
}

/// ADR-0734 point 9: the store's retained bytes are one term of
/// `structure_bytes`, charged once, and the oracle never reaches a row —
/// [`Graph::recompute_used`] rebuilds the counter to exactly the oracle's
/// figure with the store attached.
#[test]
fn the_accounting_oracle_charges_the_store_once_without_a_read() {
    let graph = Graph::default();
    graph.begin_write().unwrap();
    graph
        .create_node(
            vec!["P".into()],
            BTreeMap::from([("age".into(), Value::Int(30))]),
        )
        .unwrap();
    graph.commit_write();

    let without_store = graph.accounted_bytes();
    assert!(
        graph.attach_prop_store(Arc::new(AccountingOnlyStore { retained: 4096 })),
        "the store attaches"
    );
    // The structure walk calls no read and no drain: a panic here is the
    // failure, and the store's one term is exactly its retained bytes.
    assert_eq!(
        graph.accounted_bytes() - without_store,
        4096,
        "the store is one term of the oracle"
    );
    graph.recompute_used();
    assert_eq!(
        graph.used_bytes(),
        graph.accounted_bytes(),
        "recompute_used rebuilt the counter from the oracle with the store attached"
    );
}

#[test]
fn default_store_answers_point_through_the_trait() {
    let graph = Graph::default();
    graph.begin_write().unwrap();
    let ann = graph
        .create_node(
            vec!["P".into()],
            BTreeMap::from([
                ("age".into(), Value::Int(30)),
                ("name".into(), Value::String("ann".into())),
            ]),
        )
        .unwrap();
    let bare = graph
        .create_node(vec!["P".into()], BTreeMap::new())
        .unwrap();
    graph.commit_write();

    let ts = graph.commit_ts();
    let age = graph.interner.key_id("age").unwrap();
    let store: &dyn PropStore = &graph;

    // point, and the compact read path beside it
    assert_eq!(store.point(ts, ann, age).unwrap(), Some(Value::Int(30)));
    assert_eq!(store.point(ts, bare, age).unwrap(), None);
    assert_eq!(graph.node_prop_at(ann, ts, "age"), Some(Value::Int(30)));
    assert_eq!(
        graph.node_prop_id_at(ann, ts, age),
        store.point(ts, ann, age).unwrap()
    );
}

#[test]
fn a_second_attach_reports_the_drop_and_keeps_the_first_store() {
    let graph = Graph::default();
    assert!(
        graph.attach_prop_store(Arc::new(TestStore::one_key(
            relate_names::PropKeyId::from_raw(1)
        ))),
        "first attach wins"
    );
    assert!(
        !graph.attach_prop_store(Arc::new(TestStore::one_key(
            relate_names::PropKeyId::from_raw(2)
        ))),
        "the second attach reports that its store was dropped"
    );
    let published = graph
        .attached_prop_store()
        .expect("the first store stays published");
    assert!(published.carries(relate_names::PropKeyId::from_raw(1)));
    assert!(
        !published.carries(relate_names::PropKeyId::from_raw(2)),
        "the second store was not published"
    );
}

/// A graph of divergent records: differing key sets and orders, strings,
/// an empty node, and one 300-property node (escape count header, two-byte
/// key ids). Returns the graph, its node ids and a key id never stored.
fn divergent_graph() -> (Graph, Vec<NodeId>, Vec<relate_names::PropKeyId>) {
    let graph = Graph::default();
    graph.begin_write().unwrap();
    let mut ids = Vec::new();
    let mut make = |props: Vec<(String, Value)>| {
        ids.push(
            graph
                .create_node(vec!["P".into()], props.into_iter().collect())
                .unwrap(),
        );
    };
    make(vec![
        ("a".into(), Value::Int(1)),
        ("b".into(), Value::String("x".into())),
        ("c".into(), Value::Bool(true)),
    ]);
    make(vec![
        ("c".into(), Value::Bool(false)),
        ("a".into(), Value::Int(-5)),
    ]);
    make(vec![]);
    make(vec![
        ("a".into(), Value::Int(i64::MAX)),
        ("b".into(), Value::String("y".repeat(300).into())),
        ("d".into(), Value::Float(1.5)),
    ]);
    make((0..300).map(|i| (format!("k{i}"), Value::Int(i))).collect());
    make(vec![
        ("a".into(), Value::Int(9)),
        ("k299".into(), Value::Int(3)),
    ]);
    graph.commit_write();
    let kids = ["a", "b", "c", "d", "k0", "k299"]
        .into_iter()
        .map(|k| graph.interner.key_id(k).unwrap())
        .collect();
    (graph, ids, kids)
}

#[test]
fn batch_views_equal_per_key_reads_over_divergent_records() {
    let (graph, ids, kids) = divergent_graph();
    let ts = graph.commit_ts();
    let absent = relate_names::PropKeyId::from_raw(u32::MAX - 1);
    let mut all_kids: Vec<Option<relate_names::PropKeyId>> =
        kids.iter().copied().map(Some).collect();
    all_kids.push(None);
    all_kids.push(Some(absent));
    // A missing node id reads as no value, like a deleted one.
    let mut rows = ids.clone();
    rows.push(NodeId::MAX);
    let mut home = ViewScratch::default();
    for batch in [&rows[..], &rows[1..4], &rows[..0], &rows[..]] {
        let mut outs = vec![vec![None; batch.len()]; all_kids.len()];
        graph
            .point_batches_through(None, ts, batch, &all_kids, &mut outs, &mut home)
            .unwrap();
        for (kid, out) in all_kids.iter().zip(&outs) {
            let expected: Vec<Option<Value>> = batch
                .iter()
                .map(|&id| kid.and_then(|kid| graph.node_prop_row(id, ts, kid)))
                .collect();
            assert_eq!(out, &expected, "key {kid:?}");
        }
    }
    // A key the attached store carries is read through the store seam, the
    // rest through the shared views.
    let mirror: BTreeMap<(NodeId, relate_names::PropKeyId), Value> = rows
        .iter()
        .filter_map(|&id| {
            graph
                .node_prop_row(id, ts, kids[0])
                .map(|value| ((id, kids[0]), value))
        })
        .collect();
    graph.attach_prop_store(Arc::new(TestStore {
        kids: vec![kids[0]],
        values: mirror,
        ..TestStore::default()
    }));
    let store = graph.attached_prop_store().cloned().unwrap();
    let mut outs = vec![vec![None; rows.len()]; kids.len()];
    let some: Vec<Option<relate_names::PropKeyId>> = kids.iter().copied().map(Some).collect();
    graph
        .point_batches_through(Some(store.as_ref()), ts, &rows, &some, &mut outs, &mut home)
        .unwrap();
    for (kid, out) in kids.iter().zip(&outs) {
        let expected: Vec<_> = rows
            .iter()
            .map(|&id| graph.node_prop_row(id, ts, *kid))
            .collect();
        assert_eq!(out, &expected, "key {kid:?}");
    }
}

#[test]
fn a_batch_of_int_properties_allocates_nothing_per_row() {
    let graph = Graph::default();
    graph.begin_write().unwrap();
    let ids: Vec<NodeId> = (0..1024)
        .map(|i| {
            graph
                .create_node(
                    vec!["P".into()],
                    BTreeMap::from([
                        ("age".into(), Value::Int(i)),
                        ("flag".into(), Value::Bool(i % 2 == 0)),
                    ]),
                )
                .unwrap()
        })
        .collect();
    graph.commit_write();
    let ts = graph.commit_ts();
    let kids = [
        Some(graph.interner.key_id("age").unwrap()),
        Some(graph.interner.key_id("flag").unwrap()),
    ];
    let mut outs = vec![vec![None; ids.len()]; 2];
    let mut home = ViewScratch::default();
    // The first batch grows the scratch; the next ones reuse it.
    graph
        .point_batches_through(None, ts, &ids, &kids, &mut outs, &mut home)
        .unwrap();
    let grown = home.capacity();
    assert!(grown >= ids.len());
    let ((), allocs, _) = crate::test_support::allocations(|| {
        graph
            .point_batches_through(None, ts, &ids, &kids, &mut outs, &mut home)
            .unwrap();
    });
    assert_eq!(
        allocs, 0,
        "no allocation for a warmed batch of int/bool props"
    );
    assert_eq!(home.capacity(), grown, "the scratch is reused, not regrown");
    assert_eq!(outs[0][5], Some(Value::Int(5)));
    assert_eq!(outs[1][5], Some(Value::Bool(false)));
}

#[test]
fn a_store_read_error_surfaces_and_never_falls_back_to_the_compact_record() {
    let graph = Graph::default();
    graph.begin_write().unwrap();
    let ann = graph
        .create_node(
            vec!["P".into()],
            BTreeMap::from([
                ("age".into(), Value::Int(30)),
                ("name".into(), Value::String("ann".into())),
            ]),
        )
        .unwrap();
    graph.commit_write();
    let ts = graph.commit_ts();
    let age = graph.interner.key_id("age").unwrap();
    let name = graph.interner.key_id("name").unwrap();

    // The store carries `age` and its batch read fails: the error surfaces
    // through the provided point-of-one and through the seam resolution —
    // the compact record's value must not answer for a carried key.
    let failing = TestStore {
        fail_reads: true,
        ..TestStore::one_key(age)
    };
    assert!(
        failing.point(ts, ann, age).is_err(),
        "a carried key's read error surfaces"
    );
    assert!(graph.point_through(Some(&failing), ts, ann, age).is_err());

    // A key the store does not carry is the compact fallback's, never the
    // error's.
    assert_eq!(
        graph.point_through(Some(&failing), ts, ann, name),
        Ok(Some(Value::String("ann".into())))
    );
}

/// `RETURN n`, `properties(n)` and `keys(n)` over the same graph, so the
/// store-on answers are compared with the compact records' own.
fn whole_node_rows(graph: &Graph) -> Vec<Vec<Vec<Value>>> {
    [
        "MATCH (n) RETURN n",
        "MATCH (n) RETURN properties(n)",
        "MATCH (n) RETURN keys(n)",
    ]
    .iter()
    .map(|query| exec_cypher_on(&ExecGraph::read(graph), query).rows)
    .collect()
}

#[test]
fn whole_node_batch_answers_as_the_compact_records() {
    let graph = Graph::default();
    graph.begin_write().unwrap();
    let ids: Vec<NodeId> = (0..5)
        .map(|i| {
            graph
                .create_node(
                    vec!["P".into()],
                    BTreeMap::from([
                        ("x".into(), Value::Int(i)),
                        ("name".into(), Value::String(format!("n{i}").into())),
                    ]),
                )
                .unwrap()
        })
        .collect();
    graph.commit_write();
    let ts = graph.commit_ts();
    let kx = graph.interner.key_id("x").unwrap();
    let kn = graph.interner.key_id("name").unwrap();

    let store_off = whole_node_rows(&graph);

    // The mirror answers the compact records' own values, so an identical
    // answer proves the batch path, not a coincidental one.
    let mut values = BTreeMap::new();
    for &id in &ids {
        values.insert((id, kx), graph.node_prop_id_at(id, ts, kx).unwrap());
        values.insert((id, kn), graph.node_prop_id_at(id, ts, kn).unwrap());
    }
    assert!(graph.attach_prop_store(Arc::new(TestStore {
        kids: vec![kx, kn],
        values,
        fail_reads: false,
        ..TestStore::default()
    })));
    let store_on = whole_node_rows(&graph);

    assert_eq!(
        store_on, store_off,
        "the whole-node batch changed an answer"
    );
}

#[test]
fn whole_node_batch_merges_a_carried_key_over_the_compact_record() {
    let graph = Graph::default();
    graph.begin_write().unwrap();
    let id = graph
        .create_node(
            vec!["P".into()],
            BTreeMap::from([("x".into(), Value::Int(7))]),
        )
        .unwrap();
    graph.commit_write();
    let kx = graph.interner.key_id("x").unwrap();
    // A key no compact record carries: the store owns it, and the batch read
    // must merge it into the materialized row and the key list.
    let tag = graph.interner.intern_key("tag");

    let store_off = whole_node_rows(&graph);
    assert!(graph.attach_prop_store(Arc::new(TestStore {
        kids: vec![kx, tag],
        values: BTreeMap::from([((id, kx), Value::Int(7)), ((id, tag), Value::Int(1))]),
        fail_reads: false,
        ..TestStore::default()
    })));
    let store_on = whole_node_rows(&graph);

    assert_ne!(
        store_on, store_off,
        "the carried key did not reach the rows"
    );
    let Value::List(keys) = &store_on[2][0][0] else {
        panic!("keys(n) did not answer a list");
    };
    assert!(
        keys.iter().any(|key| key == &Value::String("tag".into())),
        "keys(n) misses the store's carried key: {keys:?}"
    );
}
