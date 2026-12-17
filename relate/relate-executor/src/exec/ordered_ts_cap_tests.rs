//! Tests for the ordered `ORDER BY r.ts DESC LIMIT` cap (ADR-0035, REL8-3593).
//!
//! Split from `pushdown_tests.rs` so that file stays well under the 1k-line
//! ceiling and the ordered-hop contract has one home.

use super::test_support::{exec_cypher, hub_ts_out};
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

    for (full_q, p1_q, p2_q, expected) in [
        (
            "MATCH (a:A)-[r:R]->(b) WITH b AS r ORDER BY r.ts DESC RETURN r.ts AS ts",
            "MATCH (a:A)-[r:R]->(b) WITH b AS r ORDER BY r.ts DESC LIMIT 1 RETURN r.ts AS ts",
            "MATCH (a:A)-[r:R]->(b) WITH b AS r ORDER BY r.ts DESC SKIP 1 LIMIT 1 RETURN r.ts AS ts",
            vec![9, 1],
        ),
        (
            "MATCH (a:A)-[r:R]->(b) RETURN b AS r ORDER BY r.ts DESC",
            "MATCH (a:A)-[r:R]->(b) RETURN b AS r ORDER BY r.ts DESC LIMIT 1",
            "MATCH (a:A)-[r:R]->(b) RETURN b AS r ORDER BY r.ts DESC SKIP 1 LIMIT 1",
            vec![9, 1],
        ),
        (
            "MATCH (a:A)-[r:R]->(b) WITH {ts: b.ts} AS r ORDER BY r.ts DESC RETURN r.ts AS ts",
            "MATCH (a:A)-[r:R]->(b) WITH {ts: b.ts} AS r ORDER BY r.ts DESC LIMIT 1 RETURN r.ts AS ts",
            "MATCH (a:A)-[r:R]->(b) WITH {ts: b.ts} AS r ORDER BY r.ts DESC SKIP 1 LIMIT 1 RETURN r.ts AS ts",
            vec![9, 1],
        ),
        // Incoming edges too:
        (
            "MATCH (b)<-[r:R]-(a:A) WITH b AS r ORDER BY r.ts DESC RETURN r.ts AS ts",
            "MATCH (b)<-[r:R]-(a:A) WITH b AS r ORDER BY r.ts DESC LIMIT 1 RETURN r.ts AS ts",
            "MATCH (b)<-[r:R]-(a:A) WITH b AS r ORDER BY r.ts DESC SKIP 1 LIMIT 1 RETURN r.ts AS ts",
            vec![9, 1],
        ),
    ] {
        let full = exec_cypher(&g, full_q);
        let p1 = exec_cypher(&g, p1_q);
        let p2 = exec_cypher(&g, p2_q);
        assert_eq!(p1.rows, full.rows[0..1], "{p1_q}");
        assert_eq!(p2.rows, full.rows[1..2], "{p2_q}");
        if full_q.contains("RETURN r.ts AS ts") {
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

/// REL8-3761 / GitHub #2104: `WITH/RETURN DISTINCT` over a volatile expression
/// (`rand()`, `randomUUID()`) must decline `DistinctLimitCap` so the cap does
/// not stop MATCH early on one random sample before the projection resamples.
#[test]
fn distinct_limit_cap_declines_volatile_expressions_and_preserves_guaranteed_values() {
    let g = Graph::default();
    g.begin_write().unwrap();
    for i in 1..=128_i64 {
        g.create_node(
            vec!["D".into()],
            BTreeMap::from([("i".into(), Value::Int(i))]),
        )
        .unwrap();
    }
    g.commit_write();

    let query = "MATCH (n:D) \
                 WITH DISTINCT CASE WHEN n.i = 127 THEN true WHEN n.i = 128 THEN false \
                 ELSE rand() < 0.5 END AS k LIMIT 2 \
                 RETURN count(*) AS capped";
    for run in 0..30 {
        let res = exec_cypher(&g, query);
        assert_eq!(
            res.rows,
            vec![vec![Value::Int(2)]],
            "run {run}: guaranteed true & false must both survive LIMIT 2"
        );
    }

    // Direct cap-gate check: volatile expressions decline, stable expressions still arm.
    let view = ExecGraph::read(&g);
    let params = BTreeMap::new();
    for (cypher, expect_cap) in [
        (
            "MATCH (n:D) RETURN DISTINCT randomUUID() AS u LIMIT 2",
            false,
        ),
        (
            "MATCH (n:D) WITH DISTINCT rand() < 0.5 AS k LIMIT 2 RETURN k",
            false,
        ),
        ("MATCH (n:D) WITH DISTINCT n.i AS k LIMIT 2 RETURN k", true),
    ] {
        let q = relate_front::parse_and_lower(cypher).expect("parse");
        let cap = super::match_cap::distinct_limit_cap(&q.parts[0].clauses[1..], &view, &params)
            .expect("cap gate");
        assert_eq!(cap.is_some(), expect_cap, "{cypher}");
    }
}
