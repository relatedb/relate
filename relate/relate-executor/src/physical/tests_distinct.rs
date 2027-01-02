//! `DistinctKeyScan` physical operator tests (ADR-1083 S5):
//! ordered `RETURN DISTINCT n.k ORDER BY n.k|alias [ASC|DESC] [SKIP s] [LIMIT l]`
//! and `RETURN count(DISTINCT n.k)` lowering, `USING SCAN` pruning, non-key
//! residual soundness guard, sort elision on `IS NOT NULL` / `NOT (n.k IS NULL)`,
//! `PROFILE` read bounds across syntactic perturbations, and `ChooseAccess`
//! open-time fallback on mixed `Int`/`Float`, `NaN`, pending writes, and
//! property defaults.

use std::collections::BTreeMap;

use relate_core::Value;

use super::plan::PhysicalOp;
use super::test_support::{any_op, compile, run_at, run_both};
use crate::exec::test_support::exec_autocommit;
use crate::graph::Graph;

fn has_distinct_key_scan(op: &PhysicalOp) -> bool {
    any_op(op, &|o| matches!(o, PhysicalOp::DistinctKeyScan { .. }))
}

fn has_concat(op: &PhysicalOp) -> bool {
    any_op(op, &|o| matches!(o, PhysicalOp::Concat { .. }))
}

fn seed_facets(distinct_keys: i64, copies_per_key: i64, nulls: i64) -> Graph {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE RANGE INDEX ix_facet_k FOR (n:Facet) ON (n.k)").unwrap();
    exec_autocommit(&g, "CREATE RANGE INDEX ix_facet_s FOR (n:Facet) ON (n.s)").unwrap();
    exec_autocommit(
        &g,
        &format!(
            "UNWIND range(1, {distinct_keys}) AS k \
             UNWIND range(0, {copies}) AS c \
             CREATE (:Facet {{k: k, s: 'k_' + toString(k + 100), tag: c}})",
            copies = copies_per_key - 1
        ),
    )
    .unwrap();
    if nulls > 0 {
        exec_autocommit(
            &g,
            &format!("UNWIND range(1, {nulls}) AS i CREATE (:Facet {{tag: i}})"),
        )
        .unwrap();
    }
    g
}

#[test]
fn ordered_distinct_lowers_to_distinct_key_scan_and_honors_guards() {
    let g = seed_facets(50, 10, 5);
    let empty = BTreeMap::new();

    // Nullable ordered DISTINCT lowers to ChooseAccess with DistinctKeyScan + Concat.
    let nullable = compile(
        &g,
        "MATCH (n:Facet) RETURN DISTINCT n.k ORDER BY n.k ASC LIMIT 3",
    )
    .expect("lowers");
    assert!(matches!(nullable.root, PhysicalOp::ChooseAccess { .. }));
    assert!(has_distinct_key_scan(&nullable.root));
    assert!(has_concat(&nullable.root));

    // Non-null guards elide Concat (no null scan arm).
    for q in [
        "MATCH (n:Facet) WHERE n.k IS NOT NULL RETURN DISTINCT n.k ORDER BY n.k ASC LIMIT 3",
        "MATCH (n:Facet) WHERE NOT (n.k IS NULL) RETURN DISTINCT n.k ORDER BY n.k DESC LIMIT 3",
        "MATCH (n:Facet WHERE n.k IS NOT NULL) RETURN DISTINCT n.k AS val ORDER BY val ASC LIMIT 3",
        "MATCH (n:Facet) WHERE n.k >= 10 AND n.k < 30 RETURN DISTINCT n.k ORDER BY n.k DESC LIMIT 3",
    ] {
        let p = compile(&g, q).expect("lowers");
        assert!(has_distinct_key_scan(&p.root), "{q}");
        assert!(!has_concat(&p.root), "non-null guard elides Concat: {q}");
    }

    // USING SCAN prunes DistinctKeyScan (falls back to TopK(Distinct(NodeScan))).
    let scan = compile(
        &g,
        "MATCH (n:Facet) USING SCAN n:Facet RETURN DISTINCT n.k ORDER BY n.k ASC LIMIT 3",
    )
    .expect("lowers to TopK(Distinct(NodeScan))");
    assert!(!has_distinct_key_scan(&scan.root));
    assert!(any_op(&scan.root, &|o| matches!(
        o,
        PhysicalOp::Distinct { .. }
    )));

    // Non-key residual MUST NOT use DistinctKeyScan (soundness: lowest-id
    // representative in a bucket may fail n.tag = 9 while another node passes).
    let non_key = compile(
        &g,
        "MATCH (n:Facet) WHERE n.tag = 9 RETURN DISTINCT n.k ORDER BY n.k ASC LIMIT 5",
    )
    .expect("lowers to fallback");
    assert!(!has_distinct_key_scan(&non_key.root));
    let rows = run_both(
        &g,
        "MATCH (n:Facet) WHERE n.tag = 9 RETURN DISTINCT n.k ORDER BY n.k ASC LIMIT 5",
        &empty,
    );
    assert_eq!(rows.len(), 5);

    // PROFILE perturbation check: 500 nodes (50 keys x 10 copies), LIMIT 3 reads <= 4 nodes.
    let pin = g.pin_now().unwrap();
    let lo_params = BTreeMap::from([("lo".into(), Value::Int(10))]);
    for (q, params) in [
        (
            "MATCH (n:Facet) WHERE n.k IS NOT NULL RETURN DISTINCT n.k ORDER BY n.k ASC LIMIT 3",
            &empty,
        ),
        (
            "MATCH (n:Facet WHERE n.k IS NOT NULL) RETURN DISTINCT n.k AS v ORDER BY v DESC LIMIT 3",
            &empty,
        ),
        (
            "MATCH (n:Facet) WHERE n.k >= $lo RETURN DISTINCT n.k ORDER BY n.k ASC LIMIT 3",
            &lo_params,
        ),
    ] {
        let (res, metrics) = run_at(&g, pin.ts(), q, params, true);
        assert_eq!(res.unwrap().rows.len(), 3, "{q}");
        let reads: u64 = metrics.iter().map(|m| m.reads.node_reads).sum();
        assert!(
            reads <= 4,
            "DistinctKeyScan LIMIT 3 over 500 nodes must read <= 4 nodes, got {reads} for {q}"
        );
    }
}

#[test]
fn ordered_distinct_matches_interpreter_across_nulls_windows_and_fallbacks() {
    let g = seed_facets(20, 8, 4);
    let empty = BTreeMap::new();
    let page_params = BTreeMap::from([
        ("lo".into(), Value::Int(5)),
        ("hi".into(), Value::Int(15)),
        ("s".into(), Value::Int(2)),
        ("l".into(), Value::Int(4)),
    ]);

    for (q, params) in [
        (
            "MATCH (n:Facet) RETURN DISTINCT n.k ORDER BY n.k ASC",
            &empty,
        ),
        (
            "MATCH (n:Facet) RETURN DISTINCT n.k ORDER BY n.k DESC",
            &empty,
        ),
        (
            "MATCH (n:Facet) RETURN DISTINCT n.k ORDER BY n.k DESC LIMIT 1",
            &empty,
        ),
        (
            "MATCH (n:Facet) RETURN DISTINCT n.k ORDER BY n.k ASC SKIP 19 LIMIT 5",
            &empty,
        ),
        (
            "MATCH (n:Facet) WHERE n.k IS NOT NULL RETURN DISTINCT n.k AS val ORDER BY val DESC SKIP $s LIMIT $l",
            &page_params,
        ),
        (
            "MATCH (n:Facet) WHERE n.k >= $lo AND n.k < $hi RETURN DISTINCT n.k ORDER BY n.k ASC SKIP $s LIMIT $l",
            &page_params,
        ),
        (
            "MATCH (n:Facet) WHERE n.s IS NOT NULL RETURN DISTINCT n.s ORDER BY n.s DESC LIMIT 4",
            &empty,
        ),
        (
            "MATCH (n:Facet) USING SCAN n:Facet RETURN DISTINCT n.k ORDER BY n.k DESC LIMIT 4",
            &empty,
        ),
    ] {
        run_both(&g, q, params);
    }

    // Open-time fallback: mixed Int/Float (1 and 1.0 deduplicate to 1) + NaN.
    exec_autocommit(&g, "CREATE (:Facet {k: 1.0, tag: 99})").unwrap();
    exec_autocommit(&g, "CREATE (:Facet {k: 0.0 / 0.0, tag: 99})").unwrap();
    exec_autocommit(&g, "CREATE (:Facet {k: 0.0 / 0.0, tag: 99})").unwrap();
    for q in [
        "MATCH (n:Facet) RETURN DISTINCT n.k ORDER BY n.k ASC LIMIT 5",
        "MATCH (n:Facet) RETURN DISTINCT n.k ORDER BY n.k DESC LIMIT 5",
    ] {
        let pin = g.pin_now().unwrap();
        let (on, _) = run_at(&g, pin.ts(), q, &empty, true);
        let (off, _) = run_at(&g, pin.ts(), q, &empty, false);
        let (on, off) = (on.unwrap(), off.unwrap());
        assert_eq!(on.rows.len(), off.rows.len(), "{q}");
        for (a, b) in on.rows.iter().zip(off.rows.iter()) {
            assert!(a[0].order_by_cmp(&b[0]).is_eq(), "{q}: {a:?} vs {b:?}");
        }
    }
}

#[test]
fn distinct_count_uses_distinct_key_scan_and_falls_back_cleanly() {
    let g = seed_facets(10, 40, 6);
    let empty = BTreeMap::new();

    for q in [
        "MATCH (n:Facet) RETURN count(DISTINCT n.k)",
        "MATCH (n:Facet) WHERE n.k IS NOT NULL RETURN count(DISTINCT n.k)",
        "MATCH (n:Facet) WHERE NOT (n.k IS NULL) RETURN count(DISTINCT n.k)",
        "MATCH (n:Facet) WHERE n.k >= 3 AND n.k <= 7 RETURN count(DISTINCT n.k)",
        "MATCH (n:Facet) WHERE n.k IS NULL RETURN count(DISTINCT n.k)",
    ] {
        let p = compile(&g, q).expect("lowers");
        assert!(has_distinct_key_scan(&p.root), "{q}");
        run_both(&g, q, &empty);
    }

    // USING SCAN prunes DistinctKeyScan to Aggregate([CountDistinct], NodeScan).
    let scan = compile(
        &g,
        "MATCH (n:Facet) USING SCAN n:Facet RETURN count(DISTINCT n.k)",
    )
    .expect("lowers");
    assert!(!has_distinct_key_scan(&scan.root));
    run_both(
        &g,
        "MATCH (n:Facet) USING SCAN n:Facet RETURN count(DISTINCT n.k)",
        &empty,
    );

    // PROFILE read count: 400 non-null nodes across 10 keys -> reads <= 15 nodes.
    let pin = g.pin_now().unwrap();
    let (res, metrics) = run_at(
        &g,
        pin.ts(),
        "MATCH (n:Facet) RETURN count(DISTINCT n.k)",
        &empty,
        true,
    );
    assert_eq!(res.unwrap().rows, vec![vec![Value::Int(10)]]);
    let reads: u64 = metrics.iter().map(|m| m.reads.node_reads).sum();
    assert!(
        reads <= 15,
        "count(DISTINCT n.k) over 400 nodes / 10 keys must read <= 15 nodes, got {reads}"
    );

    // Mixed Int/Float + NaN: DistinctKeyScan declines at open, fallback matches interpreter.
    exec_autocommit(&g, "CREATE (:Facet {k: 1.0})").unwrap();
    exec_autocommit(&g, "CREATE (:Facet {k: 0.0 / 0.0})").unwrap();
    exec_autocommit(&g, "CREATE (:Facet {k: 0.0 / 0.0})").unwrap();
    let rows = run_both(&g, "MATCH (n:Facet) RETURN count(DISTINCT n.k)", &empty);
    assert_eq!(rows.len(), 1);
}
