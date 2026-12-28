//! The physical grouped row count's tests (ADR-1065): its answers against
//! the interpreter through a store that declines every pushed fold, and its
//! plan shape across the predicate spellings. Split from [`super::tests`] to
//! keep each file under the 1000-line gate.

use std::collections::BTreeMap;

use relate_core::Value;

use super::tests::{operator_kinds, plan_query};
use super::try_compile_physical;
use crate::exec::test_support::exec_autocommit;
use crate::exec::{execute_read_at, ExecRequest, ReadAdmission};
use crate::graph::Graph;

/// A serving store that answers no pushed fold leaves the grouped count
/// counting through its accumulate seat, and that path answers exactly as the
/// interpreter across the key's output position, an inline pattern predicate,
/// a clause `WHERE`, a `$param`, `OR`, `NOT` and a `LIMIT`.
#[test]
fn a_declining_store_keeps_the_grouped_count_matching_the_interpreter() {
    let g = Graph::default();
    let _ = exec_autocommit(
        &g,
        "CREATE (:P {i: 5, s: 'x'}), (:P {i: 7, s: 'y'}), (:P {i: 5, s: 'z'}), (:Q {i: 5})",
    );
    // A store that carries no key declines every pushed fold (and the
    // filter's pushdown), so each chunk counts through the accumulate seat.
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
        "MATCH (n:P) RETURN n.i AS k, count(*) AS c",
        "MATCH (n:P) RETURN count(*) AS c, n.i AS k",
        "MATCH (n:P) RETURN id(n) AS k, count(n) AS c",
        "MATCH (n:P) WHERE n.s <> 'y' RETURN n.s AS k, count(*) AS c",
        "MATCH (n:P {s: 'x'}) RETURN n.s AS k, count(*) AS c",
        "MATCH (n:P) WHERE n.i = $lim RETURN n.i AS k, count(*) AS c",
        "MATCH (n:P) WHERE n.i = 5 OR n.s = 'y' RETURN n.i AS k, count(n) AS c",
        "MATCH (n:P) WHERE NOT n.i = 5 RETURN n.i AS k, count(*) AS c",
        "MATCH (n:P) RETURN n.i AS k, count(*) AS c LIMIT 1",
        "MATCH (n:P) WHERE n.i > 100 RETURN n.i AS k, count(*) AS c",
    ] {
        let lp = plan_query(q);
        let phys = try_compile_physical(&lp, &g, &schema)
            .unwrap_or_else(|| panic!("the grouped count must lower to physical: {q}"));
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
        .expect("the grouped count runs");
        let interp_res = crate::exec::test_support::try_exec_cypher_params(&g, q, &params).unwrap();
        assert!(
            crate::exec::test_support::same_rows(&phys_res, &interp_res),
            "the interpreter's rows moved for {q}"
        );
    }
}

/// Every perturbation keeps the grouped count as its root operator.
#[test]
fn grouped_count_plan_shape_over_perturbations() {
    let g = Graph::default();
    let _ = exec_autocommit(&g, "CREATE (:P {i: 5, s: 'x'}), (:P {i: 7, s: 'y'})");
    let schema = g.schema_snapshot();
    let shape = |cypher: &str| {
        let lp = plan_query(cypher);
        let phys = try_compile_physical(&lp, &g, &schema)
            .unwrap_or_else(|| panic!("the grouped count declined: {cypher}"));
        let mut kinds = Vec::new();
        operator_kinds(&phys.root, &mut kinds);
        kinds
    };
    let bare = shape("MATCH (n:P) RETURN n.i AS k, count(*) AS c");
    let range = shape("MATCH (n:P) WHERE n.i > 3 RETURN n.i AS k, count(*) AS c");
    let inline = shape("MATCH (n:P {i: 5}) RETURN n.i AS k, count(*) AS c");
    let clause = shape("MATCH (n:P WHERE n.i = 5) RETURN n.i AS k, count(*) AS c");
    let param = shape("MATCH (n:P) WHERE n.i = $lim RETURN n.i AS k, count(*) AS c");
    let or = shape("MATCH (n:P) WHERE n.i = 5 OR n.i = 7 RETURN n.i AS k, count(*) AS c");
    let not = shape("MATCH (n:P) WHERE NOT n.i = 5 RETURN n.i AS k, count(*) AS c");
    let mirrored = shape("MATCH (n:P) WHERE 3 < n.i RETURN n.i AS k, count(*) AS c");
    assert_eq!(bare, ["GroupedCount", "NodeScan"]);
    assert_eq!(range, ["GroupedCount", "Filter", "NodeScan"]);
    for (spelling, kinds) in [("inline", &inline), ("clause", &clause), ("param", &param)] {
        assert_eq!(
            kinds,
            &["GroupedCount", "NodeIndexSeek"],
            "equality spelling {spelling} moved the grouped count's operator"
        );
    }
    assert_eq!(inline, clause, "inline vs clause WHERE");
    assert_eq!(clause, param, "$param vs literal");
    assert_eq!(mirrored, range, "reversed vs forward comparison");
    assert_eq!(or, range, "OR vs the plain filter chain");
    assert_eq!(not, range, "NOT vs the plain filter chain");
    for kinds in [
        &bare, &range, &inline, &clause, &param, &or, &not, &mirrored,
    ] {
        assert_eq!(kinds.first(), Some(&"GroupedCount"), "the root moved");
    }
}
