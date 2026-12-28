//! ADR-1065's PROFILE facts over the wire (feature acceptance a-9): a
//! store-on `PROFILE` statement reports the pushed predicate's and fold's
//! answered batches, the zone-map pruned row groups and the decoded group
//! columns as production counters, its root carries the statement's
//! engine-level store working set, and a store-off statement reports none
//! of them. The fold's head `MATCH` `Rows` is correct or absent (ADR-0866)
//! — never a fabricated number. Read through the plan's JSON wire form
//! (`PlanNode::to_value` -> `plan_node_wire`), the shape Browser and the
//! HTTP API consume.

use relate::{Connection, OpenOptions};
use relate_model::wire::{plan_keys, plan_node_wire, PlanMetricsWire};

use super::{exclusive, seeded_store, store_on};

/// 64 self-looping nodes in 8-row row groups: `i` rises with the id, so a
/// bound prunes whole groups, the hop's end-node predicate reaches the
/// store's pushed filter, and a property projection decodes the rest.
const SEED: &str =
    "UNWIND range(0, 63) AS i CREATE (n:N {i: i * 10, s: 'v' + toString(i)})-[:R]->(n)";

/// Every node's decoded PROFILE metric set, pre-order, from the plan wire.
fn wire_metrics(node: &relate_model::CypherValue, out: &mut Vec<PlanMetricsWire>) {
    let wire = plan_node_wire(node);
    if let Some(metrics) = wire.metrics() {
        out.push(metrics.clone());
    }
    for child in wire.children {
        wire_metrics(child, out);
    }
}

/// Run one `PROFILE` statement and answer its nodes' metric sets plus the
/// root's statement-level store working set, as the JSON wire carries them.
fn profile(conn: &mut Connection, statement: &str) -> (Vec<PlanMetricsWire>, Option<i64>) {
    let result = conn
        .query(&format!("PROFILE {statement}"))
        .unwrap_or_else(|error| panic!("PROFILE failed: {statement}: {error}"));
    let root = result.plan_root().expect("PROFILE stamps a plan tree");
    let wire = relate_core::value_to_cypher(&root.to_value());
    let mut metrics = Vec::new();
    wire_metrics(&wire, &mut metrics);
    let store_bytes = plan_node_wire(&wire).statement_store_working_set_bytes;
    (metrics, store_bytes)
}

/// One counter summed over the statement's nodes.
fn total(metrics: &[PlanMetricsWire], counter: fn(&PlanMetricsWire) -> u64) -> u64 {
    metrics.iter().map(counter).sum()
}

/// The four production counters move on the store-on open and stay zero on
/// the store-off open; the statement's engine-level store working set rides
/// the root only when the store decoded something, and the fold's `Rows`
/// stays correct or absent (ADR-0866).
#[test]
fn profile_reports_the_store_pushdown_counters_and_the_engine_store_term() {
    let _exclusive = exclusive();
    // 8-row row groups so a dozen nodes carry several groups to prune and
    // decode.
    let (on_dir, on) =
        relate_executor::with_column_group_rows(8, || seeded_store(store_on(), SEED));
    let (off_dir, off) =
        relate_executor::with_column_group_rows(8, || seeded_store(OpenOptions::default(), SEED));
    assert!(on.vortex_parts() >= 1, "the store-on side has a source");
    assert_eq!(off.vortex_parts(), 0, "the store-off oracle has no source");
    let mut on_conn = on.connect().unwrap();
    let mut off_conn = off.connect().unwrap();

    // The filter probe: the hop's end-node predicate `m.i < 300` reaches the
    // store's pushed filter over the expanded morsel, and the zone map prunes
    // the groups whose minimum is at or above 300.
    const FILTER: &str = "MATCH (n:N)-[:R]->(m:N) WHERE m.i < 300 RETURN count(*) AS c";
    let (on_metrics, on_store) = profile(&mut on_conn, FILTER);
    let (off_metrics, off_store) = profile(&mut off_conn, FILTER);
    assert!(
        total(&on_metrics, |m| m.store.filter_pushed) > 0,
        "the store's pushed predicate answered a batch: {on_metrics:?}"
    );
    assert!(
        total(&on_metrics, |m| m.store.zone_pruned) > 0,
        "the zone map pruned whole row groups: {on_metrics:?}"
    );
    assert!(
        on_store.is_some_and(|bytes| bytes > 0),
        "the pushed filter's decoded groups charge the statement's store working set"
    );
    assert_eq!(
        total(&on_metrics, |m| m.store.fold_pushed),
        0,
        "a filter statement pushed no fold"
    );
    let counters: [fn(&PlanMetricsWire) -> u64; 4] = [
        |m| m.store.filter_pushed,
        |m| m.store.fold_pushed,
        |m| m.store.zone_pruned,
        |m| m.store.decoded_groups,
    ];
    for counter in counters {
        assert_eq!(
            total(&off_metrics, counter),
            0,
            "store-off reports no store counter"
        );
    }
    assert!(
        off_store.is_none(),
        "a store-off statement carries no store working set"
    );

    // The projection probe decodes the typed group columns.
    const PROJECT: &str = "MATCH (n:N)-[:R]->(m:N) WHERE m.i < 300 RETURN id(m) AS id";
    let (on_metrics, on_store) = profile(&mut on_conn, PROJECT);
    assert!(
        total(&on_metrics, |m| m.store.decoded_groups) > 0,
        "the scan projection decoded group columns: {on_metrics:?}"
    );
    assert!(
        on_store.unwrap_or(0) > 0,
        "the decoded cache growth reports as the statement's store working set"
    );
    let (off_metrics, off_store) = profile(&mut off_conn, PROJECT);
    assert_eq!(total(&off_metrics, |m| m.store.decoded_groups), 0);
    assert!(
        off_store.is_none(),
        "store-off charges no store working set"
    );

    // The fold probe: the zero-hop count's aggregate pushdown.
    const COUNT: &str = "MATCH (n:N) RETURN count(n) AS c";
    let (on_metrics, _) = profile(&mut on_conn, COUNT);
    assert!(
        total(&on_metrics, |m| m.store.fold_pushed) > 0,
        "the store's pushed fold answered a batch: {on_metrics:?}"
    );
    let (off_metrics, _) = profile(&mut off_conn, COUNT);
    assert_eq!(total(&off_metrics, |m| m.store.fold_pushed), 0);

    // The zero-hop scan filter: the count lane offers the scan's surviving
    // batch to the store's pushed fold (or its pushed filter, when the fold
    // declines), and the store-off statement takes the compact-record route —
    // no store counter moves on any node.
    const SCAN_FILTER: &str = "MATCH (n:N) WHERE n.i < 300 RETURN count(n) AS c";
    let (scan_on_metrics, _) = profile(&mut on_conn, SCAN_FILTER);
    assert!(
        total(&scan_on_metrics, |m| m.store.filter_pushed)
            + total(&scan_on_metrics, |m| m.store.fold_pushed)
            > 0,
        "the store answered the zero-hop scan filter: {scan_on_metrics:?}"
    );
    // The `NOT` spelling of the same scan filter: the store-off route is the
    // row evaluator's batch path, and no store counter moves there either.
    const SCAN_NOT: &str = "MATCH (n:N) WHERE NOT n.i = 300 RETURN count(n) AS c";
    let (off_metrics, off_store) = profile(&mut off_conn, SCAN_NOT);
    for counter in counters {
        assert_eq!(
            total(&off_metrics, counter),
            0,
            "the store-off NOT scan filter reports no store counter"
        );
    }
    assert!(
        off_store.is_none(),
        "the store-off NOT scan filter charges no store working set"
    );
    let (off_metrics, off_store) = profile(&mut off_conn, SCAN_FILTER);
    for counter in counters {
        assert_eq!(
            total(&off_metrics, counter),
            0,
            "the store-off scan filter reports no store counter"
        );
    }
    assert!(
        off_store.is_none(),
        "the store-off scan filter charges no store working set"
    );

    // ADR-0866: the fold's head `MATCH` reports the rows it matched or no
    // `Rows` at all — never a number the engine did not count.
    for metrics in on_metrics.iter().filter(|m| m.store.fold_pushed > 0) {
        if let Some(rows) = metrics.rows {
            assert_eq!(rows, 64, "the fold's matched rows are the label's 64 nodes");
        }
    }

    // Nothing in the profile path moved an answer.
    let rows = |conn: &mut Connection, statement: &str| -> Vec<Vec<String>> {
        conn.query(statement)
            .unwrap()
            .rows
            .into_iter()
            .map(|row| row.iter().map(ToString::to_string).collect())
            .collect()
    };
    for statement in [FILTER, PROJECT, COUNT, SCAN_FILTER, SCAN_NOT] {
        let off_rows = rows(&mut off_conn, statement);
        assert_eq!(
            rows(&mut on_conn, statement),
            off_rows,
            "store-on diverged on {statement}"
        );
    }

    // The wire keys are the one vocabulary table, never a hand-typed name.
    assert_eq!(
        plan_keys::STORE_GROUP_KEYS,
        [
            plan_keys::STORE_FILTER_PUSHED,
            plan_keys::STORE_FOLD_PUSHED,
            plan_keys::STORE_ZONE_PRUNED,
            plan_keys::STORE_DECODED_GROUPS
        ]
    );
    drop((on_dir, off_dir));
}

/// The raw JSON args carry the four keys exactly when the store engaged the
/// clause, and the root carries the statement store term — the spelling a
/// Browser or HTTP consumer reads, pinned independently of the typed
/// decoder.
#[test]
fn the_store_group_and_statement_term_ride_the_json_args() {
    let _exclusive = exclusive();
    let (_dir, db) = relate_executor::with_column_group_rows(8, || seeded_store(store_on(), SEED));
    let mut conn = db.connect().unwrap();
    let result = conn
        .query("PROFILE MATCH (n:N)-[:R]->(m:N) WHERE m.i < 300 RETURN count(*) AS c")
        .unwrap();
    let root = result.plan_root().expect("PROFILE stamps a plan tree");
    let wire = relate_core::value_to_cypher(&root.to_value());
    // The store group rides the MATCH operator's own args, not the root's.
    let mut carries_group = false;
    let mut stack = vec![&wire];
    while let Some(node_value) = stack.pop() {
        let node = plan_node_wire(node_value);
        carries_group |= node.args.contains_key(plan_keys::STORE_FILTER_PUSHED);
        stack.extend(node.children.iter());
    }
    assert!(
        carries_group,
        "the pushed filter's count rides a plan node's args"
    );
    let store_bytes = plan_node_wire(&wire)
        .statement_store_working_set_bytes
        .expect("the root carries the statement's store working set");
    assert!(store_bytes > 0);
}
