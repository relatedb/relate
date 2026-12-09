//! The seam's second implementation: a plain in-memory [`PropertyColumns`]
//! runs the same operator paths the Vortex source serves — the point read,
//! the batched read, the scan chunk with its zone, the aggregate fold, the
//! statistics build, the census and the index builders — and a failing fake
//! makes those builders surface the typed error (ADR-0734 point 8).

use std::collections::BTreeMap;
use std::sync::Arc;

use relate_catalog::ConstraintDef;
use relate_core::{Node, PropertyMap, Value};
use relate_model::ConstraintType;

use crate::exec::test_support::{same_rows, try_exec_cypher};
use crate::graph::prop_read::memory::{FailingColumns, MemoryColumns, MemoryGroup};
use crate::graph::prop_read::PropertyColumns;
use crate::graph::Graph;

const PROMOTED: &str = "k";

/// The one population row's properties: the promoted `k` and the residual
/// `other`.
fn props(i: i64) -> BTreeMap<String, Value> {
    BTreeMap::from([
        ("other".to_string(), Value::Int(i * 7)),
        (PROMOTED.to_string(), Value::Int(i % 16)),
    ])
}

/// The store-off arm — every key in its compact record.
fn store_off(rows: i64) -> Graph {
    let graph = Graph::default();
    graph.begin_write().unwrap();
    for i in 0..rows {
        graph.create_node(vec!["Item".into()], props(i)).unwrap();
    }
    graph.commit_write();
    graph
}

/// The memory-tier arm: the same rows restored with the promoted key left to
/// the attached in-memory tier, exactly the loader's store-on shape.
fn memory_tier(rows: i64, group_rows: usize) -> (Graph, Arc<dyn PropertyColumns>) {
    let graph = Graph::default();
    graph.set_commit_ts(16);
    let mut residual = props(0);
    residual.remove(PROMOTED);
    let nodes: Vec<Node> = (0..rows)
        .map(|i| Node {
            id: i,
            labels: Arc::new(vec!["Item".to_string()]),
            properties: PropertyMap::share(PropertyMap::from(residual.clone())),
        })
        .collect();
    graph.load_checkpoint_nodes(&nodes).unwrap();
    graph.finish_restore();
    graph.rebuild_indexes().unwrap();
    let ts = graph.commit_ts();
    let ids = graph.all_node_ids_at(ts);
    let kid = graph.interner.intern(PROMOTED);
    let name: Arc<str> = graph.interner.get(kid);
    let mut groups = Vec::new();
    for chunk in ids.chunks(group_rows) {
        let cells: Vec<Option<Value>> = chunk.iter().map(|i| Some(Value::Int(i % 16))).collect();
        groups.push(MemoryGroup {
            ids: chunk.to_vec(),
            columns: vec![(kid, Arc::clone(&name), cells)],
        });
    }
    let tier: Arc<dyn PropertyColumns> = Arc::new(MemoryColumns::new(groups));
    assert!(graph.attach_columns(Arc::clone(&tier)), "the tier attaches");
    (graph, tier)
}

/// The in-memory tier answers the point read, the batched read, the scan
/// chunk with its zone, the aggregate fold, the statistics build, the census
/// and the index builders the way the compact records answer store-off.
#[test]
fn the_memory_tier_runs_the_same_operator_paths() {
    let rows = 40;
    let (g, _tier) = memory_tier(rows, 8);
    let ts = g.commit_ts();
    let ids = g.all_node_ids_at(ts);

    // Point and batched reads.
    assert_eq!(
        g.node_prop_at(3, ts, PROMOTED).unwrap(),
        Some(Value::Int(3))
    );
    let mut out = vec![None; ids.len()];
    let view = crate::overlay::ExecGraph::read_at(&g, ts);
    view.node_prop_batch(
        &ids,
        &(
            relate_names::SmallName::from_name(PROMOTED),
            relate_names::Token::Unresolved,
        ),
        &mut out,
    )
    .unwrap();
    assert_eq!(out[5], Some(Value::Int(5)));

    // The scan chunk with its zone.
    let kid = g.interner.intern(PROMOTED);
    let column = g
        .columnar_scan_column(kid, &ids, ts)
        .unwrap()
        .expect("the tier answers the column");
    assert_eq!(column.value_at(7), Value::Int(7));
    assert!(column.zone().min_max().is_some(), "the zone is seeded");

    // The zone check's own read.
    let groups = g
        .columnar_zone_groups(&ids, &[PROMOTED], ts)
        .unwrap()
        .expect("the tier answers zones");
    assert_eq!(
        groups.len(),
        (rows / 8) as usize,
        "one group per row-group window"
    );
    assert_eq!(groups[0].zones.len(), 1);
    assert!(groups[0].zones[0].is_some());

    // The aggregate fold.
    let query = "MATCH (n:Item) RETURN count(n.k) AS c, sum(n.k) AS s, \
                 min(n.k) AS mi, max(n.k) AS ma";
    let on = try_exec_cypher(&g, query).unwrap();
    let off = try_exec_cypher(&store_off(rows), query).unwrap();
    assert!(
        same_rows(&on, &off),
        "the aggregate fold matches store-off: on={:?} off={:?}",
        on.rows,
        off.rows
    );

    // The statistics build.
    assert!(g.key_stats_named("Item", PROMOTED).is_none());
    assert_eq!(
        g.build_pending_key_stats(usize::MAX, || true).unwrap(),
        1,
        "the requested label was built"
    );
    let stats = g
        .key_stats_named("Item", PROMOTED)
        .expect("the promoted key's statistics are published");
    assert_eq!(stats.count, rows as u64);

    // The census counts the tier's promoted cells (the research-only
    // harness, ADR-0476's quarantine).
    #[cfg(feature = "research")]
    {
        let census = g.heap_census().unwrap();
        assert!(census.node_props >= rows as u64);
    }

    // The index builders: the equality pair streams the tier's column.
    g.rebuild_indexes().unwrap();
    let postings = g
        .equality_postings("Item", PROMOTED, &Value::Int(3))
        .unwrap();
    assert!(postings.contains(&3), "the promoted value is posted");
}

/// The failing fake surfaces from every builder: the statistics build, the
/// census, the index builder and the constraint backfill all return the
/// typed storage error, never a silently under-counted answer.
#[test]
fn a_failing_tier_surfaces_its_error_from_every_builder() {
    let g = Graph::default();
    g.set_commit_ts(16);
    let nodes: Vec<Node> = (0..16)
        .map(|i| {
            let mut residual = props(i);
            residual.remove(PROMOTED);
            Node {
                id: i,
                labels: Arc::new(vec!["Item".to_string()]),
                properties: PropertyMap::share(PropertyMap::from(residual)),
            }
        })
        .collect();
    g.load_checkpoint_nodes(&nodes).unwrap();
    g.finish_restore();
    g.rebuild_indexes().unwrap();
    // Intern the promoted name so the tier's kid resolves, then attach the
    // fake through the same seam the real tier uses.
    let kid = g.interner.intern(PROMOTED);
    let failing: Arc<dyn PropertyColumns> = FailingColumns::new(vec![kid]);
    assert!(g.attach_columns(failing));

    // The statistics build.
    assert!(g.key_stats_named("Item", PROMOTED).is_none());
    let error = g
        .build_pending_key_stats(usize::MAX, || true)
        .expect_err("the statistics build surfaces the decode failure");
    assert!(error.to_string().contains("failing tier"), "{error}");

    // The census (the research-only harness, ADR-0476's quarantine).
    #[cfg(feature = "research")]
    assert!(g.heap_census().is_err(), "the census surfaces the failure");

    // The index builder.
    assert!(
        g.equality_postings("Item", PROMOTED, &Value::Int(3))
            .is_err(),
        "the index builder surfaces the failure"
    );

    // The constraint backfill.
    g.install_named_constraint(ConstraintDef {
        name: "unique_k".into(),
        relationship: false,
        label: "Item".into(),
        properties: vec![PROMOTED.into()],
        kind: ConstraintType::Unique.as_str().to_string(),
        property_type: None,
        enforced_label: None,
    })
    .unwrap();
    assert!(
        g.rebuild_constraint_keys().is_err(),
        "the constraint backfill surfaces the failure"
    );
}

/// An abort whose index rebuild fails — here a promoted-key decode on a
/// restored row — still closes the write window and advances the epoch
/// before the captured error travels back: the graph is never left in a
/// write because a rebuild failed.
#[cfg(feature = "vortex-store")]
#[test]
fn abort_write_closes_the_window_when_the_rebuild_fails() {
    let g = Graph::default();
    g.set_commit_ts(16);
    let nodes: Vec<Node> = (0..16)
        .map(|i| {
            let mut residual = props(i);
            residual.remove(PROMOTED);
            Node {
                id: i,
                labels: Arc::new(vec!["Item".to_string()]),
                properties: PropertyMap::share(PropertyMap::from(residual)),
            }
        })
        .collect();
    g.load_checkpoint_nodes(&nodes).unwrap();
    g.finish_restore();
    g.rebuild_indexes().unwrap();
    // Every promoted read fails from here on, so the abort's rebuild does.
    let kid = g.interner.intern(PROMOTED);
    assert!(g.attach_columns(FailingColumns::new(vec![kid])));
    g.install_named_constraint(ConstraintDef {
        name: "unique_k".into(),
        relationship: false,
        label: "Item".into(),
        properties: vec![PROMOTED.into()],
        kind: ConstraintType::Unique.as_str().to_string(),
        property_type: None,
        enforced_label: None,
    })
    .unwrap();

    let epoch = g.write_epoch_snapshot();
    g.begin_write().unwrap();
    assert!(g.in_write_window(), "the write window is open");
    let error = g
        .abort_write()
        .expect_err("the rebuild surfaces the promoted decode failure");
    assert!(error.to_string().contains("failing tier"), "{error}");
    assert!(!g.in_write_window(), "the write window is closed");
    assert_eq!(
        g.write_epoch_snapshot(),
        epoch + 2,
        "the begin and the abort both advance the epoch"
    );
}
