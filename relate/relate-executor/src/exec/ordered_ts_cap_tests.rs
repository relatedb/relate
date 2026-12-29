//! Tests for the ordered `ORDER BY r.ts DESC LIMIT` cap (ADR-0035, REL8-3593).
//!
//! Split from `pushdown_tests.rs` so that file stays well under the 1k-line
//! ceiling and the ordered-hop contract has one home.

use super::test_support::{
    error_of, exec_autocommit, exec_cypher, hub_ts_out, try_exec_cypher, try_exec_cypher_params,
    Builder,
};
use super::*;
use crate::graph::Graph;

fn ts_col(r: &QueryResult) -> Vec<i64> {
    r.rows.iter().map(|row| row[0].as_int().unwrap()).collect()
}

#[test]
fn order_by_rel_ts_desc_limit_stops_neighbor_walk() {
    let g = hub_ts_out(80);
    take_neighbor_walks();
    let limited = exec_cypher(
        &g,
        "MATCH (a:A {id: 0})-[t:E]->(b) RETURN t.ts AS ts ORDER BY t.ts DESC LIMIT 20",
    );
    let walks = take_neighbor_walks();
    let full = exec_cypher(
        &g,
        "MATCH (a:A {id: 0})-[t:E]->(b) RETURN t.ts AS ts ORDER BY t.ts DESC",
    );
    assert_eq!(ts_col(&limited), ts_col(&full)[..20]);
    assert_eq!(ts_col(&limited), (60..80).rev().collect::<Vec<_>>());
    assert_eq!(walks, 20);
}

#[test]
fn order_by_rel_ts_alias_and_skip_limit() {
    let g = hub_ts_out(80);
    take_neighbor_walks();
    let page = exec_cypher(
        &g,
        "MATCH (a:A {id: 0})-[t:E]->(b) \
             RETURN t.ts AS ts ORDER BY ts DESC SKIP 3 LIMIT 4",
    );
    let walks = take_neighbor_walks();
    assert_eq!(ts_col(&page), vec![76, 75, 74, 73]);
    assert_eq!(walks, 7);
}

#[test]
fn order_by_rel_ts_with_limit_stops() {
    let g = hub_ts_out(80);
    take_neighbor_walks();
    let r = exec_cypher(
        &g,
        "MATCH (a:A {id: 0})-[t:E]->(b) \
             WITH t.ts AS ts ORDER BY ts DESC LIMIT 20 RETURN ts",
    );
    let walks = take_neighbor_walks();
    assert_eq!(ts_col(&r), (60..80).rev().collect::<Vec<_>>());
    assert_eq!(walks, 20);
}

#[test]
fn order_by_rel_ts_incoming_stops() {
    let g = Graph::default();
    g.begin_write().unwrap();
    let hub = g
        .create_node(
            vec!["B".into()],
            BTreeMap::from([("id".into(), Value::Int(0))]),
        )
        .unwrap();
    for i in 0..40 {
        let n = g.create_node(vec!["A".into()], BTreeMap::new()).unwrap();
        g.create_rel(
            n,
            hub,
            "E".into(),
            BTreeMap::from([("ts".into(), Value::Int(i))]),
        )
        .unwrap();
    }
    g.commit_write();
    take_neighbor_walks();
    let r = exec_cypher(
        &g,
        "MATCH (b:B {id: 0})<-[t:E]-(a) RETURN t.ts AS ts ORDER BY t.ts DESC LIMIT 5",
    );
    let walks = take_neighbor_walks();
    assert_eq!(ts_col(&r), vec![39, 38, 37, 36, 35]);
    assert_eq!(walks, 5);
}

#[test]
fn set_rel_ts_reorders_before_limit() {
    let g = hub_ts_out(80);
    g.begin_write().unwrap();
    let old = g
        .lookup_nodes(
            &["B".into()],
            &BTreeMap::from([("k".into(), Value::Int(0))]),
        )
        .unwrap()[0];
    let hub = g
        .lookup_nodes(
            &["A".into()],
            &BTreeMap::from([("id".into(), Value::Int(0))]),
        )
        .unwrap()[0];
    let rid = g
        .neighbors(hub, relate_ir::Direction::Outgoing)
        .into_iter()
        .find(|&id| g.rel(id).is_some_and(|r| r.end == old))
        .unwrap();
    g.set_property_rel(rid, "ts", Value::Int(1000)).unwrap();
    g.commit_write();
    take_neighbor_walks();
    let r = exec_cypher(
        &g,
        "MATCH (a:A {id: 0})-[t:E]->(b) RETURN t.ts AS ts ORDER BY t.ts DESC LIMIT 1",
    );
    let walks = take_neighbor_walks();
    assert_eq!(ts_col(&r), vec![1000]);
    assert_eq!(walks, 1);
}

#[test]
fn deleted_newest_are_skipped_then_limit_stops() {
    let g = hub_ts_out(80);
    g.begin_write().unwrap();
    let hub = g
        .lookup_nodes(
            &["A".into()],
            &BTreeMap::from([("id".into(), Value::Int(0))]),
        )
        .unwrap()[0];
    let newest: Vec<_> = g
        .neighbors(hub, relate_ir::Direction::Outgoing)
        .into_iter()
        .take(10)
        .collect();
    for rid in newest {
        g.delete_rel(rid);
    }
    g.commit_write();
    take_neighbor_walks();
    let r = exec_cypher(
        &g,
        "MATCH (a:A {id: 0})-[t:E]->(b) RETURN t.ts AS ts ORDER BY t.ts DESC LIMIT 20",
    );
    let walks = take_neighbor_walks();
    assert_eq!(ts_col(&r), (50..70).rev().collect::<Vec<_>>());
    assert_eq!(walks, 20);
}

#[test]
fn order_by_rel_ts_asc_does_not_early_stop() {
    let g = hub_ts_out(80);
    take_neighbor_walks();
    let r = exec_cypher(
        &g,
        "MATCH (a:A {id: 0})-[t:E]->(b) RETURN t.ts AS ts ORDER BY t.ts ASC LIMIT 5",
    );
    let walks = take_neighbor_walks();
    assert_eq!(ts_col(&r), vec![0, 1, 2, 3, 4]);
    assert_eq!(walks, 80);
}

#[test]
fn order_by_rel_ts_keeps_other_return_cols() {
    let g = hub_ts_out(80);
    take_neighbor_walks();
    let r = exec_cypher(
        &g,
        "MATCH (a:A {id: 0})-[t:E]->(b) RETURN b.k AS k ORDER BY t.ts DESC LIMIT 5",
    );
    let walks = take_neighbor_walks();
    assert_eq!(ts_col(&r), vec![79, 78, 77, 76, 75]);
    assert_eq!(walks, 5);
}

#[test]
fn order_by_node_prop_does_not_early_stop() {
    let g = hub_ts_out(80);
    take_neighbor_walks();
    let r = exec_cypher(
        &g,
        "MATCH (a:A {id: 0})-[t:E]->(b) RETURN b.k AS k ORDER BY b.k DESC LIMIT 5",
    );
    let walks = take_neighbor_walks();
    assert_eq!(ts_col(&r), vec![79, 78, 77, 76, 75]);
    assert_eq!(walks, 80);
}

/// REL8-3593 / GitHub #1996: multiple expansion anchors each hold a locally
/// ts-DESC adjacency list, not one globally ordered stream — `ORDER BY r.ts
/// DESC LIMIT` must agree with the full sort slice across both creation orders,
/// both directions, SKIP, and aliases.
#[test]
fn order_by_rel_ts_desc_limit_across_multiple_anchors_matches_full_sort() {
    for pair in [[1_i64, 10], [10, 1]] {
        let g = Graph::default();
        g.begin_write().unwrap();
        for ts in pair {
            let a = g.create_node(vec!["A".into()], BTreeMap::new()).unwrap();
            let b = g.create_node(vec!["B".into()], BTreeMap::new()).unwrap();
            g.create_rel(
                a,
                b,
                "E".into(),
                BTreeMap::from([("ts".into(), Value::Int(ts))]),
            )
            .unwrap();
        }
        g.commit_write();

        for (full_q, lim_q, skip_q) in [
            (
                "MATCH (a:A)-[r:E]->(b) RETURN r.ts AS ts ORDER BY r.ts DESC",
                "MATCH (a:A)-[r:E]->(b) RETURN r.ts AS ts ORDER BY r.ts DESC LIMIT 1",
                "MATCH (a:A)-[r:E]->(b) RETURN r.ts AS ts ORDER BY r.ts DESC SKIP 1 LIMIT 1",
            ),
            (
                "MATCH (a:A)-[r:E]->(b) RETURN r.ts AS ts ORDER BY ts DESC",
                "MATCH (a:A)-[r:E]->(b) RETURN r.ts AS ts ORDER BY ts DESC LIMIT 1",
                "MATCH (a:A)-[r:E]->(b) RETURN r.ts AS ts ORDER BY ts DESC SKIP 1 LIMIT 1",
            ),
            (
                "MATCH (b:B)<-[r:E]-(a) RETURN r.ts AS ts ORDER BY r.ts DESC",
                "MATCH (b:B)<-[r:E]-(a) RETURN r.ts AS ts ORDER BY r.ts DESC LIMIT 1",
                "MATCH (b:B)<-[r:E]-(a) RETURN r.ts AS ts ORDER BY r.ts DESC SKIP 1 LIMIT 1",
            ),
        ] {
            let full = ts_col(&exec_cypher(&g, full_q));
            assert_eq!(full, vec![10, 1], "{full_q}");
            assert_eq!(ts_col(&exec_cypher(&g, lim_q)), vec![10], "{lim_q}");
            assert_eq!(ts_col(&exec_cypher(&g, skip_q)), vec![1], "{skip_q}");
        }
    }
}

/// REL8-3593 / GitHub #1996: non-integer `r.ts` values (FLOAT, STRING, missing)
/// are stored as `Hop::ts == None` at the head of `cmp_ts_desc`, which does not
/// match Cypher's `ORDER BY r.ts DESC` order. Both delta and sealed tiers must
/// decline the ordered cap and return the exact full-sort slice.
#[test]
fn order_by_rel_ts_desc_limit_with_float_and_mixed_keys_matches_full_sort() {
    let g = Graph::default();
    g.begin_write().unwrap();
    let x = g.create_node(vec!["X".into()], BTreeMap::new()).unwrap();
    for val in [Value::Int(5), Value::Int(4), Value::Float(2.0)] {
        let y = g.create_node(vec!["Y".into()], BTreeMap::new()).unwrap();
        g.create_rel(x, y, "F".into(), BTreeMap::from([("ts".into(), val)]))
            .unwrap();
    }
    let m = g.create_node(vec!["M".into()], BTreeMap::new()).unwrap();
    for val in [Some(Value::Int(5)), Some(Value::String("z".into())), None] {
        let y = g.create_node(vec!["Y".into()], BTreeMap::new()).unwrap();
        let props = val
            .map(|v| BTreeMap::from([("ts".into(), v)]))
            .unwrap_or_default();
        g.create_rel(m, y, "F".into(), props).unwrap();
    }
    g.commit_write();

    // Delta tier: verify every SKIP/LIMIT page (plus ORDER BY alias) against the full sort.
    let full_x = exec_cypher(
        &g,
        "MATCH (x:X)-[r:F]->(y) RETURN r.ts AS ts ORDER BY r.ts DESC",
    );
    assert_eq!(
        full_x.rows,
        vec![
            vec![Value::Int(5)],
            vec![Value::Int(4)],
            vec![Value::Float(2.0)],
        ]
    );
    let full_m = exec_cypher(
        &g,
        "MATCH (m:M)-[r:F]->(y) RETURN r.ts AS ts ORDER BY r.ts DESC",
    );
    for (query, want) in [
        (
            "MATCH (x:X)-[r:F]->(y) RETURN r.ts AS ts ORDER BY r.ts DESC LIMIT 1",
            &full_x.rows[0..1],
        ),
        (
            "MATCH (x:X)-[r:F]->(y) RETURN r.ts AS ts ORDER BY r.ts DESC SKIP 1 LIMIT 1",
            &full_x.rows[1..2],
        ),
        (
            "MATCH (x:X)-[r:F]->(y) RETURN r.ts AS ts ORDER BY ts DESC SKIP 2 LIMIT 1",
            &full_x.rows[2..3],
        ),
        (
            "MATCH (m:M)-[r:F]->(y) RETURN r.ts AS ts ORDER BY r.ts DESC SKIP 0 LIMIT 1",
            &full_m.rows[0..1],
        ),
        (
            "MATCH (m:M)-[r:F]->(y) RETURN r.ts AS ts ORDER BY r.ts DESC SKIP 1 LIMIT 1",
            &full_m.rows[1..2],
        ),
        (
            "MATCH (m:M)-[r:F]->(y) RETURN r.ts AS ts ORDER BY r.ts DESC SKIP 2 LIMIT 1",
            &full_m.rows[2..3],
        ),
    ] {
        assert_eq!(exec_cypher(&g, query).rows, want, "{query}");
    }

    // Sealed tier: a node crossing the seal watermark with a FLOAT ts seals into
    // the arena and must still decline the ordered cap.
    let s = Graph::default();
    s.begin_write().unwrap();
    let hub = s.create_node(vec!["X".into()], BTreeMap::new()).unwrap();
    for i in 1..=80_i64 {
        let y = s.create_node(vec!["Y".into()], BTreeMap::new()).unwrap();
        let val = if i == 1 {
            Value::Float(2.5)
        } else {
            Value::Int(i)
        };
        s.create_rel(hub, y, "F".into(), BTreeMap::from([("ts".into(), val)]))
            .unwrap();
    }
    s.commit_write();
    s.gc_versions();
    let f_type = s.rel_type_id("F").expect("F rel type interned");
    assert!(
        !s.adj_all_ts_present(hub, relate_ir::Direction::Outgoing, f_type),
        "sealed chunk containing a FLOAT ts must report absent-ts"
    );
    assert_eq!(
        exec_cypher(
            &s,
            "MATCH (x:X)-[r:F]->(y) RETURN r.ts AS ts ORDER BY r.ts DESC LIMIT 1",
        )
        .rows,
        vec![vec![Value::Int(80)]]
    );
}

/// REL8-3760 / GitHub #2103: `WITH b AS r ORDER BY r.ts DESC LIMIT 1` (or a
/// map projected as `r`) shadows the relationship variable `r`, so `r.ts`
/// refers to the projected binding, not the relationship's adjacency-ordered
/// `ts`. `order_rel_ts_desc_var` must decline when `r` is shadowed, while
/// keeping unshadowed `WITH r ORDER BY r.ts DESC LIMIT 1` eligible.
#[test]
fn order_by_rel_ts_desc_limit_declines_when_alias_shadows_rel_var() {
    let g = Graph::default();
    g.begin_write().unwrap();
    let a = g.create_node(vec!["A".into()], BTreeMap::new()).unwrap();
    let b1 = g
        .create_node(
            vec!["B".into()],
            BTreeMap::from([("ts".into(), Value::Int(1))]),
        )
        .unwrap();
    let b2 = g
        .create_node(
            vec!["B".into()],
            BTreeMap::from([("ts".into(), Value::Int(9))]),
        )
        .unwrap();
    g.create_rel(
        a,
        b1,
        "R".into(),
        BTreeMap::from([("ts".into(), Value::Int(10))]),
    )
    .unwrap();
    g.create_rel(
        a,
        b2,
        "R".into(),
        BTreeMap::from([("ts".into(), Value::Int(2))]),
    )
    .unwrap();
    g.commit_write();

    for (full_q, p1_q, p2_q, expected_ts) in [
        (
            "MATCH (a:A)-[r:R]->(b) WITH b AS r ORDER BY r.ts DESC RETURN r.ts AS ts",
            "MATCH (a:A)-[r:R]->(b) WITH b AS r ORDER BY r.ts DESC LIMIT 1 RETURN r.ts AS ts",
            "MATCH (a:A)-[r:R]->(b) WITH b AS r ORDER BY r.ts DESC SKIP 1 LIMIT 1 RETURN r.ts AS ts",
            Some(vec![9, 1]),
        ),
        (
            "MATCH (a:A)-[r:R]->(b) RETURN b AS r ORDER BY r.ts DESC",
            "MATCH (a:A)-[r:R]->(b) RETURN b AS r ORDER BY r.ts DESC LIMIT 1",
            "MATCH (a:A)-[r:R]->(b) RETURN b AS r ORDER BY r.ts DESC SKIP 1 LIMIT 1",
            None,
        ),
        (
            "MATCH (a:A)-[r:R]->(b) WITH {ts: b.ts} AS r ORDER BY r.ts DESC RETURN r.ts AS ts",
            "MATCH (a:A)-[r:R]->(b) WITH {ts: b.ts} AS r ORDER BY r.ts DESC LIMIT 1 RETURN r.ts AS ts",
            "MATCH (a:A)-[r:R]->(b) WITH {ts: b.ts} AS r ORDER BY r.ts DESC SKIP 1 LIMIT 1 RETURN r.ts AS ts",
            Some(vec![9, 1]),
        ),
        // Incoming edges too:
        (
            "MATCH (b)<-[r:R]-(a:A) WITH b AS r ORDER BY r.ts DESC RETURN r.ts AS ts",
            "MATCH (b)<-[r:R]-(a:A) WITH b AS r ORDER BY r.ts DESC LIMIT 1 RETURN r.ts AS ts",
            "MATCH (b)<-[r:R]-(a:A) WITH b AS r ORDER BY r.ts DESC SKIP 1 LIMIT 1 RETURN r.ts AS ts",
            Some(vec![9, 1]),
        ),
    ] {
        let full = exec_cypher(&g, full_q);
        let p1 = exec_cypher(&g, p1_q);
        let p2 = exec_cypher(&g, p2_q);
        assert_eq!(p1.rows, full.rows[0..1], "{p1_q}");
        assert_eq!(p2.rows, full.rows[1..2], "{p2_q}");
        if let Some(expected) = expected_ts {
            assert_eq!(ts_col(&full), expected, "{full_q}");
        }
    }

    // Unshadowed `WITH r` still sorts by the relationship's `r.ts` (10 before 2).
    assert_eq!(
        ts_col(&exec_cypher(
            &g,
            "MATCH (a:A)-[r:R]->(b) WITH r ORDER BY r.ts DESC LIMIT 1 RETURN r.ts AS ts",
        )),
        vec![10]
    );
}

fn ts_projection_fixture() -> Graph {
    let b = Builder::new();
    let a = b.anon(&["A"]);
    let b1 = b.prop_node("b1", &["B"], &[("x", Value::Int(1))]);
    let b2 = b.prop_node("b2", &["B"], &[("x", Value::Int(0))]);
    // Outgoing: ts=2 -> x=1 (succeeds), ts=1 -> x=0 (divides by zero).
    b.rel(a, b1, "R", &[("ts", Value::Int(2))]);
    b.rel(a, b2, "R", &[("ts", Value::Int(1))]);
    // Incoming on a second hub: same ts=2 -> x=1, ts=1 -> x=0.
    let c = b.anon(&["C"]);
    b.rel(b1, c, "IN_R", &[("ts", Value::Int(2))]);
    b.rel(b2, c, "IN_R", &[("ts", Value::Int(1))]);
    b.done()
}

/// REL8-3860 / GitHub #2218: `ORDER BY r.ts DESC LIMIT 1` must not hide a
/// projection or inline-predicate error on a later row (e.g. `1 / b.x` when
/// the second row has `b.x = 0`) — `ordered_limit_cap` declines whenever any
/// projected item or pattern predicate can raise.
#[test]
fn order_by_rel_ts_desc_limit_preserves_projection_errors() {
    let g = ts_projection_fixture();
    for query in [
        "MATCH (a:A)-[r:R]->(b) RETURN 1 / b.x AS v ORDER BY r.ts DESC LIMIT 1",
        "MATCH (a:A)-[r:R]->(b) RETURN 1 / b.x AS v ORDER BY r.ts + 0 DESC LIMIT 1",
        "MATCH (a:A)-[r:R]->(b) WITH 1 / b.x AS v ORDER BY r.ts DESC LIMIT 1 RETURN v",
        "MATCH (c:C)<-[r:IN_R]-(b) RETURN 1 / b.x AS v ORDER BY r.ts DESC LIMIT 1",
        "MATCH (c:C)<-[r:IN_R]-(b) WITH 1 / b.x AS v ORDER BY r.ts DESC LIMIT 1 RETURN v",
        "MATCH (a:A)-[r:R]->(b) WHERE 1 / b.x > 0 RETURN r.ts AS ts ORDER BY r.ts DESC LIMIT 1",
        "MATCH (a:A)-[r:R]->(b:B WHERE 1 / b.x > 0) RETURN r.ts AS ts ORDER BY r.ts DESC LIMIT 1",
    ] {
        let err = error_of(try_exec_cypher(&g, query));
        assert!(err.contains("/ by zero"), "{query}: unexpected error {err}");
    }
}

/// Property access on a non-pattern entering variable declines the cap so that
/// an evaluation error occurring only on a dropped row is preserved.
#[test]
fn order_by_rel_ts_desc_limit_preserves_entering_variable_errors() {
    let g = ts_projection_fixture();
    // On the kept row (b.x = 1), CASE yields 100 without error; on the dropped
    // row (b.x = 0), it evaluates k.bad which raises on integer k = 1.
    let err = error_of(try_exec_cypher(
        &g,
        "WITH 1 AS k MATCH (a:A)-[r:R]->(b) RETURN (CASE b.x WHEN 1 THEN 100 ELSE k.bad END) AS v ORDER BY r.ts DESC LIMIT 1",
    ));
    assert!(
        err.contains("property access on a non-map value"),
        "unexpected error: {err}"
    );
}

/// Safe projections over pattern elements still stop after 1 neighbor walk.
#[test]
fn order_by_rel_ts_desc_limit_safe_projection_stops_after_one_walk() {
    let g = ts_projection_fixture();
    take_neighbor_walks();
    let safe = exec_cypher(
        &g,
        "MATCH (a:A)-[r:R]->(b) RETURN b.x AS x, r.ts AS ts ORDER BY r.ts DESC LIMIT 1",
    );
    let walks = take_neighbor_walks();
    assert_eq!(safe.rows, vec![vec![Value::Int(1), Value::Int(2)]]);
    assert_eq!(walks, 1);
}

/// GitHub #2220: the typed chunk stores `(ts DESC, RelId DESC)` (ADR-0035,
/// ADR-0203), so an explicit `id(r) DESC` tie-break is that stored order and
/// the ordered cap may still stop at `SKIP+LIMIT`. The page matches the full
/// sort, and an `id(r) ASC` tie — an order the chunk does not store — keeps the
/// full sort.
#[test]
fn id_desc_tie_breaks_ts_ties_in_stored_order_and_stops() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "CREATE (a:A) WITH a UNWIND range(1, 40) AS i CREATE (a)-[:R {ts: 1}]->(:B)",
    )
    .unwrap();
    let full_ids = ts_col(&exec_cypher(
        &g,
        "MATCH (a:A)-[r:R]->(b) RETURN id(r) AS id ORDER BY r.ts DESC, id(r) DESC",
    ));
    assert_eq!(full_ids.len(), 40);
    assert!(
        full_ids.windows(2).all(|w| w[0] > w[1]),
        "equal ts and strictly descending ids: {full_ids:?}"
    );

    take_neighbor_walks();
    let page = exec_cypher(
        &g,
        "MATCH (a:A)-[r:R]->(b) RETURN id(r) AS id \
             ORDER BY r.ts DESC, id(r) DESC SKIP 1 LIMIT 2",
    );
    assert_eq!(
        take_neighbor_walks(),
        3,
        "the id(r) DESC tie is the stored order: the walk stops at the page"
    );
    assert_eq!(ts_col(&page), full_ids[1..3]);

    // A descending id is the only stored tie; ascending keeps the full sort.
    let full_asc = ts_col(&exec_cypher(
        &g,
        "MATCH (a:A)-[r:R]->(b) RETURN id(r) AS id ORDER BY r.ts DESC, id(r) ASC",
    ));
    take_neighbor_walks();
    let asc = exec_cypher(
        &g,
        "MATCH (a:A)-[r:R]->(b) RETURN id(r) AS id \
             ORDER BY r.ts DESC, id(r) ASC LIMIT 2",
    );
    assert_eq!(take_neighbor_walks(), 40, "id(r) ASC keeps the full sort");
    assert_eq!(ts_col(&asc), full_asc[..2]);
}

/// GitHub #2220 differential: over a graph mixing relationship types and
/// repeating timestamps, the `id(r) DESC` page equals the full sort's slice for
/// every literal `SKIP`/`LIMIT` and for `$param` bounds, and an untyped hop —
/// which the single-typed cap declines — still answers the full sort exactly.
#[test]
fn id_desc_tie_page_matches_full_sort_over_ties_and_types() {
    let g = Graph::default();
    g.begin_write().unwrap();
    let a = g.create_node(vec!["A".into()], BTreeMap::new()).unwrap();
    // Interleave two rel types; ts repeats within each type (`i % 4`) so the id
    // tie-break decides every page.
    for i in 0..60_i64 {
        let ty = if i % 2 == 0 { "R" } else { "S" };
        let b = g.create_node(vec!["B".into()], BTreeMap::new()).unwrap();
        g.create_rel(
            a,
            b,
            ty.into(),
            BTreeMap::from([("ts".into(), Value::Int(i % 4))]),
        )
        .unwrap();
    }
    g.commit_write();

    let params = BTreeMap::from([
        ("s".to_string(), Value::Int(1)),
        ("n".to_string(), Value::Int(2)),
    ]);
    for ty in ["R", "S"] {
        let full = ts_col(&exec_cypher(
            &g,
            &format!(
                "MATCH (a:A)-[r:{ty}]->(b) RETURN id(r) AS id \
                 ORDER BY r.ts DESC, id(r) DESC"
            ),
        ));
        for (skip, limit) in [(0_i64, 3_i64), (1, 2), (7, 5), (28, 4)] {
            let q = format!(
                "MATCH (a:A)-[r:{ty}]->(b) RETURN id(r) AS id \
                 ORDER BY r.ts DESC, id(r) DESC SKIP {skip} LIMIT {limit}"
            );
            take_neighbor_walks();
            let page = exec_cypher(&g, &q);
            let walks = take_neighbor_walks();
            let lo = (skip as usize).min(full.len());
            let hi = (lo + limit as usize).min(full.len());
            assert_eq!(ts_col(&page), full[lo..hi], "{q}");
            assert_eq!(walks, hi as u64, "the walk stops at the page: {q}");
        }
        // $param bounds answer the literal page and stop at the page.
        take_neighbor_walks();
        let par = try_exec_cypher_params(
            &g,
            &format!(
                "MATCH (a:A)-[r:{ty}]->(b) RETURN id(r) AS id \
                 ORDER BY r.ts DESC, id(r) DESC SKIP $s LIMIT $n"
            ),
            &params,
        )
        .unwrap();
        assert_eq!(
            take_neighbor_walks(),
            3,
            "$param bounds stop at the page: {ty}"
        );
        assert_eq!(ts_col(&par), full[1..3]);
    }

    // An untyped hop mixes both types; the cap declines (one stored order per
    // typed chunk), so the answer is the full sort's — still exact.
    let full = ts_col(&exec_cypher(
        &g,
        "MATCH (a:A)-[r]->(b) RETURN id(r) AS id ORDER BY r.ts DESC, id(r) DESC",
    ));
    let page = exec_cypher(
        &g,
        "MATCH (a:A)-[r]->(b) RETURN id(r) AS id \
             ORDER BY r.ts DESC, id(r) DESC SKIP 1 LIMIT 2",
    );
    assert_eq!(ts_col(&page), full[1..3]);
}

/// GitHub #2220, reversed direction: an incoming `id(r) DESC` tie stops the
/// same way and matches the full sort.
#[test]
fn id_desc_tie_stops_incoming() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "CREATE (b:B) WITH b UNWIND range(1, 40) AS i \
             CREATE (:A {k: i})-[:E {ts: i % 3}]->(b)",
    )
    .unwrap();
    let full = ts_col(&exec_cypher(
        &g,
        "MATCH (b:B)<-[t:E]-(a) RETURN id(t) AS id ORDER BY t.ts DESC, id(t) DESC",
    ));
    take_neighbor_walks();
    let page = exec_cypher(
        &g,
        "MATCH (b:B)<-[t:E]-(a) RETURN id(t) AS id \
             ORDER BY t.ts DESC, id(t) DESC SKIP 1 LIMIT 2",
    );
    assert_eq!(
        take_neighbor_walks(),
        3,
        "an incoming id(r) DESC tie stops at the page"
    );
    assert_eq!(ts_col(&page), full[1..3]);
}

/// GitHub #2220, shadowed relationship: `WITH b AS r` rebinds `r`, so
/// `ORDER BY r.ts DESC, id(r) DESC` sorts the projected node, not the
/// relationship — the cap declines and the full sort answers.
#[test]
fn id_desc_tie_declines_when_rel_var_shadowed() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "CREATE (a:A) WITH a UNWIND range(1, 40) AS i \
             CREATE (a)-[:R {ts: i % 2}]->(:B {x: i})",
    )
    .unwrap();
    let full = ts_col(&exec_cypher(
        &g,
        "MATCH (a:A)-[r:R]->(b) WITH b AS r ORDER BY r.ts DESC, id(r) DESC \
             RETURN id(r) AS id",
    ));
    take_neighbor_walks();
    let page = exec_cypher(
        &g,
        "MATCH (a:A)-[r:R]->(b) WITH b AS r ORDER BY r.ts DESC, id(r) DESC \
             LIMIT 1 RETURN id(r) AS id",
    );
    assert_eq!(
        take_neighbor_walks(),
        40,
        "a shadowed rel var keeps the full sort"
    );
    assert_eq!(ts_col(&page), full[..1]);
}

/// GitHub #2220, foreign id: `id(b) DESC` ties on a different variable than the
/// ordered relationship, so the cap declines and the full sort answers.
#[test]
fn id_desc_tie_of_another_variable_declines() {
    let g = hub_ts_out(40);
    let full = ts_col(&exec_cypher(
        &g,
        "MATCH (a:A {id: 0})-[t:E]->(b) RETURN id(t) AS id \
             ORDER BY t.ts DESC, id(b) DESC",
    ));
    take_neighbor_walks();
    let page = exec_cypher(
        &g,
        "MATCH (a:A {id: 0})-[t:E]->(b) RETURN id(t) AS id \
             ORDER BY t.ts DESC, id(b) DESC LIMIT 2",
    );
    assert_eq!(
        take_neighbor_walks(),
        40,
        "an id tie of another variable keeps the full sort"
    );
    assert_eq!(ts_col(&page), full[..2]);
}
