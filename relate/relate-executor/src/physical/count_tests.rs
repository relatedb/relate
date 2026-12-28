//! The physical row count's tests (ADR-1065): its plan shape over the
//! predicate spellings, the read route that stands a store-fold plan down
//! when no store serves, and the rows its own evaluator answers through a
//! store that declines every pushed fold. Split from [`super::tests`] to keep
//! each file under the 1000-line gate.

use std::collections::BTreeMap;

use relate_core::Value;

use super::tests::{operator_kinds, plan_query};
use super::try_compile_physical;
use crate::exec::test_support::exec_autocommit;
use crate::exec::{execute_read_at, ExecRequest, ReadAdmission};
use crate::graph::Graph;

/// The count operator's plan shape over the predicate perturbations: a bare
/// count, an inline pattern predicate vs a clause `WHERE`, `$param` vs literal,
/// a mirrored comparison operand, `OR`, `NOT` and a two-property predicate all
/// lower to a `Count` over the same scan/filter chain — none declines to the
/// walker. The inline equality, the clause equality and the `$param` spelling
/// land on one `Count → NodeIndexSeek`; the range, mirrored, `OR`, `NOT` and
/// two-property spellings land on one `Count → Filter → NodeScan`.
#[test]
fn count_plan_shape_over_perturbations_stays_physical() {
    let g = Graph::default();
    let _ = exec_autocommit(&g, "CREATE (:P {i: 5, s: 'x'}), (:P {i: 7, s: 'y'})");
    let schema = g.schema_snapshot();
    let shape = |cypher: &str| {
        let lp = plan_query(cypher);
        let phys = try_compile_physical(&lp, &g, &schema)
            .unwrap_or_else(|| panic!("the physical count declined to the walker: {cypher}"));
        let mut kinds = Vec::new();
        operator_kinds(&phys.root, &mut kinds);
        kinds
    };

    let bare = shape("MATCH (n:P) RETURN count(n) AS c");
    let range = shape("MATCH (n:P) WHERE n.i > 3 RETURN count(n) AS c");
    let inline = shape("MATCH (n:P {i: 5}) RETURN count(n) AS c");
    let clause = shape("MATCH (n:P WHERE n.i = 5) RETURN count(n) AS c");
    let param = shape("MATCH (n:P) WHERE n.i = $lim RETURN count(n) AS c");
    let mirrored = shape("MATCH (n:P) WHERE 3 < n.i RETURN count(n) AS c");
    let or = shape("MATCH (n:P) WHERE n.i = 5 OR n.i = 7 RETURN count(n) AS c");
    let not = shape("MATCH (n:P) WHERE NOT n.i = 5 RETURN count(n) AS c");
    let two_prop = shape("MATCH (n:P) WHERE n.i > 3 AND n.s <> 'x' RETURN count(n) AS c");

    assert_eq!(bare, ["Count", "NodeScan"]);
    assert_eq!(range, ["Count", "Filter", "NodeScan"]);
    for (spelling, kinds) in [("inline", &inline), ("clause", &clause), ("param", &param)] {
        assert_eq!(
            kinds,
            &["Count", "NodeIndexSeek"],
            "equality spelling {spelling} moved the count's operator"
        );
    }
    assert_eq!(inline, clause, "inline vs clause WHERE");
    assert_eq!(clause, param, "$param vs literal");
    assert_eq!(mirrored, range, "reversed vs forward comparison");
    assert_eq!(or, range, "OR vs the plain filter chain");
    assert_eq!(not, range, "NOT vs the plain filter chain");
    assert_eq!(two_prop, range, "two-property predicate vs one");
    // Every perturbation keeps the count as its root operator.
    for kinds in [
        &bare, &range, &inline, &clause, &param, &mirrored, &or, &not, &two_prop,
    ] {
        assert_eq!(kinds.first(), Some(&"Count"), "the count root moved");
    }
}

/// A serving store keeps the read route on the physical engine, where a store
/// that answers no pushed fold leaves the count operator running its own
/// compiled-`NodeBytecode` row evaluator — and that evaluator answers exactly
/// the interpreter's rows across the folded shapes: a bare count, a range, an
/// equality clause and inline form, a `$param`, `OR`, `NOT`, a two-property
/// predicate, a zero answer and `LIMIT 0`.
#[test]
fn a_declining_store_keeps_the_count_row_evaluator_matching_the_interpreter() {
    let g = Graph::default();
    let _ = exec_autocommit(
        &g,
        "CREATE (:P {i: 5, s: 'x'}), (:P {i: 7, s: 'y'}), (:P {i: 5, s: 'z'})",
    );
    // A store that carries no key declines every pushed batch (the count's
    // fold and the filter's pushdown alike), so each chunk reaches the row
    // evaluator over the compact records.
    assert!(
        g.attach_prop_store(std::sync::Arc::new(
            crate::graph::test_support::TestStore::default()
        )),
        "the test store attaches to a fresh graph"
    );
    let schema = g.schema_snapshot();
    let params = BTreeMap::from([("lim".to_string(), Value::Int(5))]);
    let pin = g.pin_now().unwrap();

    for q in [
        "MATCH (n:P) RETURN count(n) AS c",
        "MATCH (n:P) RETURN count(*) AS c",
        "MATCH (n:P) WHERE n.i > 3 RETURN count(n) AS c",
        "MATCH (n:P {i: 5}) RETURN count(n) AS c",
        "MATCH (n:P WHERE n.i = 5) RETURN count(n) AS c",
        "MATCH (n:P) WHERE n.i = $lim RETURN count(n) AS c",
        "MATCH (n:P) WHERE n.i = 5 OR n.s = 'y' RETURN count(n) AS c",
        "MATCH (n:P) WHERE NOT n.i = 5 RETURN count(n) AS c",
        "MATCH (n:P) WHERE n.i > 3 AND n.s <> 'x' RETURN count(n) AS c",
        "MATCH (n:P) WHERE n.i > 100 RETURN count(n) AS c",
        "MATCH (n:P) RETURN count(n) AS c LIMIT 0",
    ] {
        let lp = plan_query(q);
        let phys = try_compile_physical(&lp, &g, &schema).expect("count must lower to physical");
        let _ = super::exec::take_physical_read_count();
        let phys_res = execute_read_at(&ReadAdmission {
            graph: &g,
            snapshot_ts: pin.ts(),
            schema: &schema,
            request: ExecRequest {
                plan: &lp,
                params: &params,
                query_text: q,
                principal: None,
                batch_commit: None,
                plan_metrics: None,
                physical: Some(&phys),
                tx_registry: None,
                query_progress: None,
            },
            cancel: None,
            ontology_document: None,
        })
        .expect("physical count runs");
        assert_eq!(
            super::exec::take_physical_read_count(),
            1,
            "a serving store keeps the count on the physical engine: {q}"
        );
        let interp_res = crate::exec::test_support::try_exec_cypher_params(&g, q, &params).unwrap();
        assert!(
            crate::exec::test_support::same_rows(&phys_res, &interp_res),
            "the interpreter's rows moved for {q}"
        );
    }
}

/// With no store attached the read route never enters the physical engine for
/// a count plan: the compiled plan stands down and the statement runs the
/// interpreter's own count fold — the store-free engine's route, the one main
/// runs — over every folded shape, and answers the same rows. The range
/// comparison and the `NOT` comparison are the two filtered-count shapes the
/// store-off A/B's `filter_scan` and `filter_not` name; both are single-node
/// row counts, so both land here and neither keeps a physical route store-off.
#[test]
fn a_store_off_count_runs_the_interpreter() {
    let g = Graph::default();
    let _ = exec_autocommit(
        &g,
        "CREATE (:P {i: 5, s: 'x'}), (:P {i: 7, s: 'y'}), (:P {i: 5, s: 'z'})",
    );
    let schema = g.schema_snapshot();
    let params = BTreeMap::from([("lim".to_string(), Value::Int(5))]);
    let pin = g.pin_now().unwrap();

    for q in [
        "MATCH (n:P) RETURN count(n) AS c",
        "MATCH (n:P) WHERE n.i > 3 RETURN count(n) AS c",
        "MATCH (n:P) WHERE NOT n.i = 5 RETURN count(n) AS c",
        "MATCH (n:P) WHERE n.i > 3 AND n.s <> 'x' RETURN count(n) AS c",
        "MATCH (n:P) RETURN n.i AS k, count(*) AS c",
        "MATCH (n:P) WHERE NOT n.i = 5 RETURN n.i AS k, count(*) AS c",
    ] {
        let lp = plan_query(q);
        let phys = try_compile_physical(&lp, &g, &schema).expect("count must lower to physical");
        let _ = super::exec::take_physical_read_count();
        let res = execute_read_at(&ReadAdmission {
            graph: &g,
            snapshot_ts: pin.ts(),
            schema: &schema,
            request: ExecRequest {
                plan: &lp,
                params: &params,
                query_text: q,
                principal: None,
                batch_commit: None,
                plan_metrics: None,
                physical: Some(&phys),
                tx_registry: None,
                query_progress: None,
            },
            cancel: None,
            ontology_document: None,
        })
        .expect("the store-off count runs");
        assert_eq!(
            super::exec::take_physical_read_count(),
            0,
            "a store-off count ran the physical engine instead of the interpreter: {q}"
        );
        let interp_res = crate::exec::test_support::try_exec_cypher_params(&g, q, &params).unwrap();
        assert!(
            crate::exec::test_support::same_rows(&res, &interp_res),
            "the interpreter's rows moved for {q}"
        );
    }
}
