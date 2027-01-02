//! PointNearestScan operator tests: the streaming POINT walk on the physical
//! plan (its recognizer, its composition, its declines and its answers).

use std::collections::BTreeMap;

use relate_core::Value;

use relate_front::parse_and_lower;
use relate_planner::LogicalPlan;

use super::plan::PhysicalOp;
use super::try_compile_physical;
use crate::exec::test_support::exec_autocommit;
use crate::exec::{execute_read_at, ExecRequest, ReadAdmission};
use crate::graph::Graph;

fn plan_query(cypher: &str) -> LogicalPlan {
    let q = parse_and_lower(cypher).expect("parse and lower");
    relate_planner::plan(q, &mut |_| false).expect("plan")
}

/// Compile `cypher` against an empty graph and assert the plan's leaf is the
/// streaming POINT walk under the expected Limit/Project/(Filter) chain.
fn point_nearest_plan(cypher: &str) -> super::PhysicalPlan {
    let g = Graph::default();
    let schema = g.schema_snapshot();
    let lp = plan_query(cypher);
    let phys = try_compile_physical(&lp, &g, &schema)
        .unwrap_or_else(|| panic!("must lower to a physical plan: {cypher}"));
    assert!(phys.has_point_nearest(), "no PointNearestScan: {cypher}");
    assert!(
        matches!(phys.root, PhysicalOp::Limit { .. }),
        "a nearest page lowers under a Limit: {cypher}"
    );
    phys
}

#[test]
fn point_nearest_lowers_the_base_query_and_its_perturbations() {
    let base = "MATCH (p:Place) RETURN p.i AS id, point.distance(p.p, point({x:0.0, y:0.0})) AS d \
                ORDER BY d, id LIMIT 3";
    for query in [
        base.to_string(),
        // inline property map instead of a clause WHERE
        "MATCH (p:Place {ok: true}) RETURN p.i AS id, \
         point.distance(p.p, point({x:0.0, y:0.0})) AS d ORDER BY d, id LIMIT 3"
            .to_string(),
        // clause WHERE, mirrored operands, a parameter origin, a parameter page
        "MATCH (p:Place) WHERE $flag = p.ok RETURN p.i AS id, \
         point.distance(point({x:0.0, y:0.0}), p.p) AS d ORDER BY d, id LIMIT $k"
            .to_string(),
        // an OR/NOT residual is still one Filter under the walk
        "MATCH (p:Place) WHERE NOT p.ok = true OR p.i > 100 RETURN p.i AS id, \
         point.distance(p.p, point({x:0.0, y:0.0})) AS d ORDER BY d, id SKIP 1 LIMIT 3"
            .to_string(),
        // distance-only projection, no tie key
        "MATCH (p:Place) RETURN point.distance(p.p, $o) AS d ORDER BY d LIMIT 2".to_string(),
        // id(n) tie key
        "MATCH (p:Place) RETURN id(p) AS nid, point.distance(p.p, point({x:1.0, y:2.0})) AS d \
         ORDER BY d, nid LIMIT 4"
            .to_string(),
    ] {
        point_nearest_plan(&query);
    }
}

#[test]
fn point_nearest_declines_the_orders_it_cannot_stream() {
    let g = Graph::default();
    let schema = g.schema_snapshot();
    for query in [
        // descending distance is not the walk's order
        "MATCH (p:Place) RETURN p.i AS id, point.distance(p.p, point({x:0.0, y:0.0})) AS d \
         ORDER BY d DESC, id LIMIT 3",
        // a computed key is not a distance
        "MATCH (p:Place) RETURN p.i AS id, point.distance(p.p, point({x:0.0, y:0.0})) AS d \
         ORDER BY d + 0 LIMIT 3",
        // no LIMIT: nothing to stop the walk
        "MATCH (p:Place) RETURN p.i AS id, point.distance(p.p, point({x:0.0, y:0.0})) AS d \
         ORDER BY d, id",
        // USING SCAN prunes the index alternative
        "MATCH (p:Place) USING SCAN p:Place RETURN p.i AS id, \
         point.distance(p.p, point({x:0.0, y:0.0})) AS d ORDER BY d, id LIMIT 3",
    ] {
        let lp = plan_query(query);
        assert!(
            try_compile_physical(&lp, &g, &schema).is_none(),
            "must decline: {query}"
        );
    }
}

/// Execute `cypher` through the physical plan and through the interpreter,
/// asserting identical columns and rows.
fn assert_nearest_parity(g: &Graph, cypher: &str, params: &BTreeMap<String, Value>) {
    let schema = g.schema_snapshot();
    let lp = plan_query(cypher);
    let phys = try_compile_physical(&lp, g, &schema)
        .unwrap_or_else(|| panic!("must lower to a physical plan: {cypher}"));
    let pin = g.pin_now().unwrap();
    let physical = execute_read_at(&ReadAdmission {
        graph: g,
        snapshot_ts: pin.ts(),
        schema: &schema,
        request: ExecRequest {
            plan: &lp,
            params,
            query_text: cypher,
            principal: None,
            batch_commit: None,
            plan_metrics: None,
            tx_registry: None,
            query_progress: None,
            physical: Some(&phys),
        },
        cancel: None,
        ontology_document: None,
    })
    .expect("physical execution succeeds");
    let interpreter =
        crate::exec::test_support::try_exec_cypher_params(g, cypher, params).expect("interpreter");
    assert_eq!(physical.columns, interpreter.columns, "{cypher}");
    assert_eq!(physical.rows, interpreter.rows, "{cypher}");
}

#[test]
fn point_nearest_matches_the_interpreter_over_ties_filters_and_pages() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "UNWIND range(1, 60) AS i CREATE (:Place:Plain {i: i, ok: i % 4 = 0, \
         p: point({x: toFloat(i % 10), y: toFloat(i / 10)})})",
    )
    .unwrap();
    // A duplicate position and a distance-3 tie, plus a null and a 3D point.
    exec_autocommit(
        &g,
        "CREATE (:Place:Plain {i: 0, ok: true, p: point({x: 0.0, y: 3.0})}), \
         (:Place:Plain {i: 99}), \
         (:Place:Plain {i: 100, p: point({x: 1.0, y: 1.0, z: 1.0})})",
    )
    .unwrap();
    exec_autocommit(&g, "CREATE POINT INDEX places FOR (p:Place) ON (p.p)").unwrap();

    let o = BTreeMap::from([(
        "o".to_string(),
        Value::point(relate_core::PointValue::cartesian_2d(0.0, 0.0)),
    )]);
    let mut k = o.clone();
    k.insert("k".to_string(), Value::Int(3));
    for (query, params) in [
        (
            "MATCH (p:Place) RETURN p.i AS id, point.distance(p.p, point({x:0.0, y:0.0})) AS d \
             ORDER BY d, id LIMIT 3",
            &o,
        ),
        (
            "MATCH (p:Place {ok: true}) RETURN p.i AS id, \
             point.distance(p.p, point({x:0.0, y:0.0})) AS d ORDER BY d, id LIMIT 3",
            &o,
        ),
        (
            "MATCH (p:Place) WHERE p.ok = true RETURN p.i AS id, \
             point.distance(p.p, $o) AS d ORDER BY d, id LIMIT 3",
            &o,
        ),
        (
            "MATCH (p:Place) RETURN point.distance(p.p, point({x:0.0, y:0.0})) AS d \
             ORDER BY d LIMIT $k",
            &k,
        ),
        (
            "MATCH (p:Place) RETURN p.i AS id, point.distance(p.p, point({x:0.0, y:0.0})) AS d \
             ORDER BY d, id SKIP 2 LIMIT 4",
            &o,
        ),
        (
            "MATCH (p:Place) RETURN id(p) AS nid, point.distance(p.p, point({x:2.0, y:2.0})) AS d \
             ORDER BY d, nid LIMIT 5",
            &o,
        ),
    ] {
        assert_nearest_parity(&g, query, params);
    }
}

#[test]
fn point_nearest_declines_without_a_point_index() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "UNWIND range(1, 20) AS i CREATE (:Place {i: i, p: point({x: toFloat(i), y: 0.0})})",
    )
    .unwrap();
    let schema = g.schema_snapshot();
    let query =
        "MATCH (p:Place) RETURN p.i AS id, point.distance(p.p, point({x:0.0, y:0.0})) AS d \
                 ORDER BY d, id LIMIT 3";
    let lp = plan_query(query);
    let phys = try_compile_physical(&lp, &g, &schema).expect("lowers structurally");
    let pin = g.pin_now().unwrap();
    let view = crate::overlay::ExecGraph::read_at(&g, pin.ts()).with_schema(&schema);
    let empty = BTreeMap::new();
    let walks = phys.open(&view, &empty).expect("opens");
    let declined = crate::physical::execute_physical_read(
        &view,
        &phys,
        &walks,
        &empty,
        crate::physical::PhysicalTerminal::Materialize,
    )
    .expect("execution returns, not errors")
    .is_none();
    assert!(
        declined,
        "no built POINT index: the interpreter must answer"
    );
}

#[test]
fn point_nearest_declines_a_page_the_tree_cannot_fill() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "UNWIND range(1, 5) AS i CREATE (:Place {i: i, p: point({x: toFloat(i), y: 0.0})}), \
         (:Place {i: 0})",
    )
    .unwrap();
    exec_autocommit(&g, "CREATE POINT INDEX places FOR (p:Place) ON (p.p)").unwrap();
    let schema = g.schema_snapshot();
    // Asking for more rows than the tree has real distances needs the
    // null-distance row: the walk declines so the interpreter completes it.
    let query =
        "MATCH (p:Place) RETURN p.i AS id, point.distance(p.p, point({x:0.0, y:0.0})) AS d \
                 ORDER BY d, id LIMIT 6";
    let lp = plan_query(query);
    let phys = try_compile_physical(&lp, &g, &schema).expect("lowers structurally");
    let pin = g.pin_now().unwrap();
    let view = crate::overlay::ExecGraph::read_at(&g, pin.ts()).with_schema(&schema);
    let empty = BTreeMap::new();
    let walks = phys.open(&view, &empty).expect("opens");
    let declined = crate::physical::execute_physical_read(
        &view,
        &phys,
        &walks,
        &empty,
        crate::physical::PhysicalTerminal::Materialize,
    )
    .expect("execution returns, not errors")
    .is_none();
    assert!(declined);
    // The interpreter answers the complete page, null row last.
    let rows = crate::exec::test_support::try_exec_cypher_params(&g, query, &empty)
        .expect("interpreter")
        .rows;
    assert_eq!(rows.len(), 6);
    assert_eq!(rows[5][1], Value::Null);
}

/// The walk stops at the page, so a residual predicate that could raise on a
/// later candidate must keep the interpreter's full scan: the plan declines
/// and the interpreter raises exactly what the unindexed twin raises.
#[test]
fn point_nearest_declines_a_residual_that_can_raise() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "UNWIND range(1,20) AS i CREATE (:Place:Plain {i:i, p:point({x:toFloat(i),y:0.0})})",
    )
    .unwrap();
    // The nearest row divides by zero.
    exec_autocommit(&g, "CREATE (:Place:Plain {i:0, p:point({x:0.0,y:0.0})})").unwrap();
    exec_autocommit(&g, "CREATE POINT INDEX places FOR (p:Place) ON (p.p)").unwrap();
    let query = "MATCH (p:Place) WHERE 10 / p.i > 1 RETURN p.i AS id, \
                 point.distance(p.p, point({x:0.0, y:0.0})) AS d ORDER BY d, id LIMIT 3";
    let lp = plan_query(query);
    assert!(
        try_compile_physical(&lp, &g, &g.schema_snapshot()).is_none(),
        "a raising residual keeps the scan"
    );
    let empty = BTreeMap::new();
    let got = crate::exec::test_support::try_exec_cypher_params(&g, query, &empty);
    let twin = crate::exec::test_support::try_exec_cypher_params(
        &g,
        &query.replace(":Place", ":Plain"),
        &empty,
    );
    match (got, twin) {
        (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string()),
        (Ok(a), Ok(b)) => assert_eq!(a.rows, b.rows),
        (a, b) => panic!(
            "diverged: ok={} ({:?}) vs ok={} ({:?})",
            a.is_ok(),
            a.err().map(|e| e.to_string()),
            b.is_ok(),
            b.err().map(|e| e.to_string())
        ),
    }
}

/// `LIMIT 0` answers nothing without evaluating the ordered expressions, in
/// both engines: a bad origin (a run-time parameter) is not raised unless a
/// row would evaluate it.
#[test]
fn point_nearest_limit_zero_matches_the_interpreter_for_a_bad_origin() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "UNWIND range(1,5) AS i CREATE (:Place {i:i, p:point({x:toFloat(i),y:0.0})})",
    )
    .unwrap();
    exec_autocommit(&g, "CREATE POINT INDEX places FOR (p:Place) ON (p.p)").unwrap();
    let query = "MATCH (p:Place) RETURN point.distance(p.p, point({x:$x, y:0.0})) AS d \
                 ORDER BY d LIMIT 0";
    let params = BTreeMap::from([("x".to_string(), Value::String("a".into()))]);
    let schema = g.schema_snapshot();
    let lp = plan_query(query);
    let phys = try_compile_physical(&lp, &g, &schema).expect("lowers structurally");
    let pin = g.pin_now().unwrap();
    let physical = execute_read_at(&ReadAdmission {
        graph: &g,
        snapshot_ts: pin.ts(),
        schema: &schema,
        request: ExecRequest {
            plan: &lp,
            params: &params,
            query_text: query,
            principal: None,
            batch_commit: None,
            plan_metrics: None,
            tx_registry: None,
            query_progress: None,
            physical: Some(&phys),
        },
        cancel: None,
        ontology_document: None,
    });
    let interpreter = crate::exec::test_support::try_exec_cypher_params(&g, query, &params);
    match (physical, interpreter) {
        (Ok(a), Ok(b)) => assert_eq!(a.rows, b.rows),
        (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string()),
        (a, b) => panic!(
            "diverged: ok={} ({:?}) vs ok={} ({:?})",
            a.is_ok(),
            a.err().map(|e| e.to_string()),
            b.is_ok(),
            b.err().map(|e| e.to_string())
        ),
    }
}
