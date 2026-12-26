//! The relationship id seek reads either operand order: `$x = id(r)` and
//! `$x = elementId(r)` must land on the same seek-anchored `Expand` as
//! `id(r) = $x`, reading one relationship instead of walking every
//! adjacency. The node-side id seek already normalises both orders
//! (`relate_ir::identity_comparison`); the relationship twin now shares
//! that policy, so the mirrored spelling is a plan-shape perturbation
//! that must not change the operator or the store work.
//!
//! Every spelling is also a differential check against the base form —
//! the seek narrows the search, never the answer.

use std::collections::BTreeMap;

use common::fixtures::connection;
use common::plan::{assert_same_shape, find_node, plan, tree_metric};
use common::rows::{column_ints, run, run_with_params};
use common::values::params;
use relate::Value;

use crate::common;

/// A hub `(:A)` with `rels` `[:R]` relationships to its own leaves, so an
/// unseeked match walks the hub's whole adjacency while a seek reads one
/// relationship. Returns the newest relationship's id, fetched by its
/// property rather than derived from insertion order, so the helper
/// survives any id-allocation change.
fn hub(conn: &mut relate::Connection, rels: i64) -> i64 {
    run(
        conn,
        &format!(
            "CREATE (a:A) WITH a UNWIND range(1, {rels}) AS i \
             CREATE (a)-[:R {{k:i}}]->(:N {{i:i}})"
        ),
    );
    let ids = column_ints(
        conn,
        &format!("MATCH ()-[r:R]->() WHERE r.k = {rels} RETURN id(r)"),
    );
    assert_eq!(ids.len(), 1, "the hub's newest rel is unique");
    ids[0]
}

/// Run both operand orders of one identity comparison and assert the
/// shared half of the parity: same rows, same operator sequence, same
/// store work. Returns both results for the caller's own assertions.
fn assert_order_symmetric(
    conn: &mut relate::Connection,
    base: &str,
    mirrored: &str,
    params: &BTreeMap<String, Value>,
) -> (relate::QueryResult, relate::QueryResult) {
    let base_res = run_with_params(conn, base, params.clone());
    let mirrored_res = run_with_params(conn, mirrored, params.clone());
    assert_eq!(
        base_res.rows, mirrored_res.rows,
        "the mirrored spelling must answer the same rows: {mirrored}"
    );

    let base_plan = plan(&base_res);
    let mirrored_plan = plan(&mirrored_res);
    assert_same_shape(base_plan, mirrored_plan);
    assert!(
        find_node(base_plan, "Expand").is_some(),
        "the walk plans an Expand operator: {base_plan:?}"
    );
    assert_eq!(
        tree_metric(mirrored_plan, |m| m.db_hits),
        tree_metric(base_plan, |m| m.db_hits),
        "the mirrored spelling must do the base form's store work: {mirrored}"
    );
    (base_res, mirrored_res)
}

/// The seek-specific half on top of [`assert_order_symmetric`]: the
/// comparison resolves the one relationship asked for, as a single read.
fn assert_seeks_one(
    conn: &mut relate::Connection,
    base: &str,
    mirrored: &str,
    params: &BTreeMap<String, Value>,
    rid: i64,
) {
    let (_, mirrored_res) = assert_order_symmetric(conn, base, mirrored, params);
    assert_eq!(
        mirrored_res.rows,
        vec![vec![Value::Int(rid)]],
        "the seeked rel is the one asked for: {mirrored}"
    );
    assert_eq!(
        tree_metric(plan(&mirrored_res), |m| m.db_hits),
        1,
        "the seek must read one relationship, not walk the adjacency: {mirrored}"
    );
}

#[test]
fn mirrored_id_equality_seeks_either_operand_order() {
    let mut conn = connection();
    let rid = hub(&mut conn, 256);

    let map = params(&[("rid", Value::Int(rid))]);
    assert_seeks_one(
        &mut conn,
        "PROFILE MATCH (a)-[r:R]->(n) WHERE id(r) = $rid RETURN id(r) AS x",
        "PROFILE MATCH (a)-[r:R]->(n) WHERE $rid = id(r) RETURN id(r) AS x",
        &map,
        rid,
    );

    // The literal spelling, both sides.
    assert_seeks_one(
        &mut conn,
        &format!("PROFILE MATCH (a)-[r:R]->(n) WHERE id(r) = {rid} RETURN id(r) AS x"),
        &format!("PROFILE MATCH (a)-[r:R]->(n) WHERE {rid} = id(r) RETURN id(r) AS x"),
        &BTreeMap::new(),
        rid,
    );
}

#[test]
fn mirrored_element_id_equality_seeks_either_operand_order() {
    let mut conn = connection();
    let rid = hub(&mut conn, 256);
    let eid = relate_core::rel_element_id(rid, relate_core::Namespace::Neo4j)
        .expect("the neo4j namespace spells an element id");

    let map = params(&[("eid", Value::String(eid.clone().into()))]);
    assert_seeks_one(
        &mut conn,
        "PROFILE MATCH (a)-[r:R]->(n) WHERE elementId(r) = $eid RETURN id(r) AS x",
        "PROFILE MATCH (a)-[r:R]->(n) WHERE $eid = elementId(r) RETURN id(r) AS x",
        &map,
        rid,
    );

    assert_seeks_one(
        &mut conn,
        &format!("PROFILE MATCH (a)-[r:R]->(n) WHERE elementId(r) = '{eid}' RETURN id(r) AS x"),
        &format!("PROFILE MATCH (a)-[r:R]->(n) WHERE '{eid}' = elementId(r) RETURN id(r) AS x"),
        &BTreeMap::new(),
        rid,
    );
}

#[test]
fn mirrored_equality_seeks_on_a_reversed_pattern() {
    let mut conn = connection();
    let rid = hub(&mut conn, 256);

    let map = params(&[("rid", Value::Int(rid))]);
    assert_seeks_one(
        &mut conn,
        "PROFILE MATCH (n)<-[r:R]-(a) WHERE id(r) = $rid RETURN id(r) AS x",
        "PROFILE MATCH (n)<-[r:R]-(a) WHERE $rid = id(r) RETURN id(r) AS x",
        &map,
        rid,
    );
}

/// The inline rule predicate is a separate path from the clause `WHERE`
/// and stays a walk today; whatever it costs, both operand orders must
/// cost the same and answer the same one rel. (A later inline seek must
/// not reintroduce the asymmetry.)
#[test]
fn inline_rule_predicate_is_order_symmetric() {
    let mut conn = connection();
    let rid = hub(&mut conn, 256);

    let map = params(&[("rid", Value::Int(rid))]);
    let (base, mirrored) = assert_order_symmetric(
        &mut conn,
        "PROFILE MATCH (a)-[r:R WHERE id(r) = $rid]->(n) RETURN id(r) AS x",
        "PROFILE MATCH (a)-[r:R WHERE $rid = id(r)]->(n) RETURN id(r) AS x",
        &map,
    );
    assert_eq!(base.rows, vec![vec![Value::Int(rid)]]);

    // The clause form and the inline form agree on the answer too (the
    // differential half: the seek narrows the search, never the result).
    let clause = run_with_params(
        &mut conn,
        "MATCH (a)-[r:R]->(n) WHERE $rid = id(r) RETURN id(r) AS x",
        map,
    );
    assert_eq!(clause.rows, mirrored.rows);
}

/// An unreadable bound matches nothing, either operand order — the seek
/// declines and the residual answers — and a valid bound still finds its
/// rel afterwards.
#[test]
fn an_unreadable_bound_matches_nothing_either_operand_order() {
    let mut conn = connection();
    let rid = hub(&mut conn, 64);

    let map = params(&[("rid", Value::String("nope".into()))]);
    for query in [
        "MATCH (a)-[r:R]->(n) WHERE id(r) = $rid RETURN id(r) AS x",
        "MATCH (a)-[r:R]->(n) WHERE $rid = id(r) RETURN id(r) AS x",
    ] {
        let rows = run_with_params(&mut conn, query, map.clone()).rows;
        assert!(rows.is_empty(), "{query}: a non-integer id matches nothing");
    }

    let rows = run_with_params(
        &mut conn,
        "MATCH (a)-[r:R]->(n) WHERE $rid = id(r) RETURN id(r) AS x",
        params(&[("rid", Value::Int(rid))]),
    )
    .rows;
    assert_eq!(rows, vec![vec![Value::Int(rid)]]);
}
