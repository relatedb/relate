//! ADR-1010 differential tests for `DistinctKeyScan` (ADR-1083 S5):
//! compares `PreviewFeature::PhysicalPlan` off (interpreter) vs on (physical
//! plan) across ordered `RETURN DISTINCT n.k`, `count(DISTINCT n.k)`, range
//! windows, `$param` bounds, `USING SCAN`, non-key residuals, mixed
//! `Int`/`Float` + `NaN` fallback, `PROFILE` read bounds, and WAL + checkpoint
//! reopen.

use std::collections::BTreeMap;

use crate::common;
use common::fixtures::{connection, gated_connection, preview_options, reopened_with};
use common::plan::{plan, tree_metric};
use common::rows::run;
use relate::{Connection, PreviewFeature, Value};

const SEED_STMTS: [&str; 4] = [
    "CREATE RANGE INDEX ix_dk_k FOR (n:DkItem) ON (n.k)",
    "CREATE RANGE INDEX ix_dk_s FOR (n:DkItem) ON (n.s)",
    "UNWIND range(1, 20) AS k \
     UNWIND range(0, 19) AS c \
     CREATE (:DkItem {k: k, s: 'v_' + toString(k + 100), tag: c})",
    "UNWIND range(1, 5) AS i CREATE (:DkItem {tag: i})",
];

fn assert_same(
    off: &mut Connection,
    on: &mut Connection,
    q: &str,
    params: &BTreeMap<String, Value>,
) {
    let r_off = off.query_with_params(q, params.clone());
    let r_on = on.query_with_params(q, params.clone());
    match (r_off, r_on) {
        (Ok(a), Ok(b)) => {
            assert_eq!(a.header.columns, b.header.columns, "{q}");
            assert_eq!(a.rows.len(), b.rows.len(), "{q}");
            for (ra, rb) in a.rows.iter().zip(b.rows.iter()) {
                assert_eq!(ra.len(), rb.len(), "{q}");
                for (va, vb) in ra.iter().zip(rb.iter()) {
                    assert!(va.order_by_cmp(vb).is_eq(), "{q}: {ra:?} vs {rb:?}");
                }
            }
        }
        (Err(e1), Err(e2)) => {
            assert_eq!(e1.to_string(), e2.to_string(), "{q}");
        }
        (a, b) => panic!("{q}: off={a:?} vs on={b:?}"),
    }
}

fn seed(c: &mut Connection) {
    for stmt in SEED_STMTS {
        run(c, stmt);
    }
}

#[test]
fn distinct_key_scan_differential_matches_interpreter_across_shapes_and_reopen() {
    let mut off = connection();
    let mut on = gated_connection(&[PreviewFeature::PhysicalPlan]);
    seed(&mut off);
    seed(&mut on);

    let empty = BTreeMap::new();
    let page_params = BTreeMap::from([
        ("lo".into(), Value::Int(4)),
        ("hi".into(), Value::Int(16)),
        ("s".into(), Value::Int(2)),
        ("l".into(), Value::Int(4)),
    ]);

    let cases: &[(&str, &BTreeMap<String, Value>)] = &[
        (
            "MATCH (n:DkItem) RETURN DISTINCT n.k ORDER BY n.k ASC",
            &empty,
        ),
        (
            "MATCH (n:DkItem) RETURN DISTINCT n.k ORDER BY n.k DESC",
            &empty,
        ),
        (
            "MATCH (n:DkItem) RETURN DISTINCT n.k ORDER BY n.k DESC LIMIT 3",
            &empty,
        ),
        (
            "MATCH (n:DkItem) WHERE n.k IS NOT NULL RETURN DISTINCT n.k AS val ORDER BY val ASC SKIP $s LIMIT $l",
            &page_params,
        ),
        (
            "MATCH (n:DkItem WHERE NOT (n.k IS NULL)) RETURN DISTINCT n.k ORDER BY n.k DESC LIMIT 3",
            &empty,
        ),
        (
            "MATCH (n:DkItem) WHERE n.k >= $lo AND n.k < $hi RETURN DISTINCT n.k ORDER BY n.k ASC SKIP $s LIMIT $l",
            &page_params,
        ),
        (
            "MATCH (n:DkItem) WHERE n.s IS NOT NULL RETURN DISTINCT n.s ORDER BY n.s DESC LIMIT 5",
            &empty,
        ),
        (
            "MATCH (n:DkItem) USING SCAN n:DkItem RETURN DISTINCT n.k ORDER BY n.k ASC LIMIT 5",
            &empty,
        ),
        (
            "MATCH (n:DkItem) WHERE n.tag = 19 RETURN DISTINCT n.k ORDER BY n.k ASC LIMIT 5",
            &empty,
        ),
        ("MATCH (n:DkItem) RETURN count(DISTINCT n.k)", &empty),
        (
            "MATCH (n:DkItem) WHERE n.k IS NOT NULL RETURN count(DISTINCT n.k)",
            &empty,
        ),
        (
            "MATCH (n:DkItem) WHERE n.k >= $lo AND n.k < $hi RETURN count(DISTINCT n.k)",
            &page_params,
        ),
        (
            "MATCH (n:DkItem) WHERE n.k IS NULL RETURN count(DISTINCT n.k)",
            &empty,
        ),
        (
            "MATCH (n:DkItem) USING SCAN n:DkItem RETURN count(DISTINCT n.k)",
            &empty,
        ),
    ];

    for &(q, params) in cases {
        assert_same(&mut off, &mut on, q, params);
    }

    // PROFILE plan-shape assertions on 405 nodes (20 distinct keys x 20 copies + 5 nulls).
    let prof_facet = on
        .query("PROFILE MATCH (n:DkItem) WHERE n.k IS NOT NULL RETURN DISTINCT n.k ORDER BY n.k DESC LIMIT 3")
        .unwrap();
    assert_eq!(
        prof_facet.rows,
        vec![
            vec![Value::Int(20)],
            vec![Value::Int(19)],
            vec![Value::Int(18)],
        ]
    );
    let facet_reads = tree_metric(plan(&prof_facet), |m| m.reads.node_reads);
    assert!(
        facet_reads <= 4,
        "DistinctKeyScan LIMIT 3 must read <= 4 nodes, got {facet_reads}"
    );

    let prof_count = on
        .query("PROFILE MATCH (n:DkItem) RETURN count(DISTINCT n.k)")
        .unwrap();
    assert_eq!(prof_count.rows, vec![vec![Value::Int(20)]]);
    let count_reads = tree_metric(plan(&prof_count), |m| m.reads.node_reads);
    assert!(
        count_reads <= 25,
        "count(DISTINCT n.k) over 20 keys must read <= 25 nodes, got {count_reads}"
    );

    // Mixed Int/Float + NaN open-time fallback parity.
    for c in [&mut off, &mut on] {
        run(c, "CREATE (:DkItem {k: 1.0, tag: 99})");
        run(c, "CREATE (:DkItem {k: 0.0 / 0.0, tag: 99})");
        run(c, "CREATE (:DkItem {k: 0.0 / 0.0, tag: 99})");
    }
    for &(q, params) in cases {
        assert_same(&mut off, &mut on, q, params);
    }

    // WAL + checkpoint reopen parity.
    let (_dir_off, mut c_off) = reopened_with(relate::OpenOptions::default(), &SEED_STMTS);
    let (_dir_on, mut c_on) = reopened_with(
        preview_options(&[PreviewFeature::PhysicalPlan]),
        &SEED_STMTS,
    );
    for &(q, params) in cases {
        assert_same(&mut c_off, &mut c_on, q, params);
    }
}
