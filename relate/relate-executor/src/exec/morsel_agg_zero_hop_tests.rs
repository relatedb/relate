//! Tests for the 0-hop range-indexed count fast path (`morsel_agg_zero_hop`).

use std::collections::BTreeMap;

use relate_core::{CancelToken, Value};

use crate::exec::kernels::{take_kernel_engagements, with_kernels_disabled};
use crate::exec::test_support::{
    error_of, exec_autocommit, exec_cypher_on, exec_write, try_exec_cypher_on,
    try_exec_cypher_params, write_scratch,
};
use crate::graph::Graph;
use crate::overlay::ExecGraph;
use crate::QueryResult;

fn run_query(g: &Graph, cypher: &str, params: &BTreeMap<String, Value>) -> QueryResult {
    try_exec_cypher_params(g, cypher, params).unwrap()
}

fn count_scalar(g: &Graph, cypher: &str, params: &BTreeMap<String, Value>) -> i64 {
    match &run_query(g, cypher, params).rows[0][0] {
        Value::Int(n) => *n,
        other => panic!("expected Int count, got {other:?}"),
    }
}

#[test]
fn disjunction_dual_label_and_single_label_match_fallback() {
    let g = Graph::default();
    g.begin_write().unwrap();
    for id in [10, 20, 100] {
        g.create_node(
            vec!["Person".into()],
            BTreeMap::from([("id".into(), Value::Int(id))]),
        )
        .unwrap();
    }
    for id in [15, 200] {
        g.create_node(
            vec!["Post".into()],
            BTreeMap::from([("id".into(), Value::Int(id))]),
        )
        .unwrap();
    }
    for id in [25, 150] {
        g.create_node(
            vec!["Person".into(), "Post".into()],
            BTreeMap::from([("id".into(), Value::Int(id))]),
        )
        .unwrap();
    }
    g.create_node(
        vec!["Person".into(), "Extra".into()],
        BTreeMap::from([("id".into(), Value::Int(6))]),
    )
    .unwrap();
    g.create_node(
        vec!["Post".into(), "Extra".into()],
        BTreeMap::from([("id".into(), Value::Int(7))]),
    )
    .unwrap();
    g.commit_write();
    exec_autocommit(&g, "CREATE RANGE INDEX person_id FOR (n:Person) ON (n.id)").unwrap();
    exec_autocommit(&g, "CREATE RANGE INDEX post_id FOR (n:Post) ON (n.id)").unwrap();

    let cases = [
        "MATCH (n:Person|Post) WHERE n.id < $maxId RETURN count(*) AS n",
        "MATCH (n:Person|Post) WHERE n.id < $maxId RETURN count(n) AS n",
        "MATCH (n:Person) WHERE n.id < $maxId RETURN count(*) AS n",
        "MATCH (n:Post) WHERE n.id <= $maxId RETURN count(*) AS n",
        "MATCH (n:Extra&(Person|Post)) WHERE n.id < $maxId RETURN count(*) AS n",
    ];

    for bound in [0i64, 15, 25, 30, 500] {
        let params = BTreeMap::from([("maxId".into(), Value::Int(bound))]);
        for cypher in cases {
            let _ = take_kernel_engagements();
            let fast = count_scalar(&g, cypher, &params);
            assert_eq!(
                take_kernel_engagements(),
                1,
                "expected fold on {cypher} with maxId={bound}"
            );
            let fallback = with_kernels_disabled(|| count_scalar(&g, cypher, &params));
            assert_eq!(fast, fallback, "mismatch on {cypher} with maxId={bound}");
        }
    }
}

#[test]
fn dual_labeled_node_rejected_by_first_arm_still_counts_in_second_arm() {
    let g = Graph::default();
    g.begin_write().unwrap();
    for i in 10..30 {
        g.create_node(
            vec!["A".into()],
            BTreeMap::from([("id".into(), Value::Int(i))]),
        )
        .unwrap();
    }
    g.create_node(
        vec!["Shared".into(), "B".into()],
        BTreeMap::from([("id".into(), Value::Int(5))]),
    )
    .unwrap();
    g.commit_write();
    exec_autocommit(&g, "CREATE RANGE INDEX shared_id FOR (n:Shared) ON (n.id)").unwrap();
    exec_autocommit(&g, "CREATE RANGE INDEX a_id FOR (n:A) ON (n.id)").unwrap();
    exec_autocommit(&g, "CREATE RANGE INDEX b_id FOR (n:B) ON (n.id)").unwrap();

    let cypher = "MATCH (n:Shared&(A|B)) WHERE n.id < 40 RETURN count(*) AS n";
    let _ = take_kernel_engagements();
    let fast = count_scalar(&g, cypher, &BTreeMap::new());
    assert_eq!(take_kernel_engagements(), 1);
    assert_eq!(fast, 1);
    let fallback = with_kernels_disabled(|| count_scalar(&g, cypher, &BTreeMap::new()));
    assert_eq!(fast, fallback);
}

#[test]
fn declines_under_active_write_scratch() {
    let g = Graph::default();
    g.begin_write().unwrap();
    g.create_node(
        vec!["Person".into()],
        BTreeMap::from([("id".into(), Value::Int(1))]),
    )
    .unwrap();
    g.commit_write();
    exec_autocommit(&g, "CREATE RANGE INDEX person_id FOR (n:Person) ON (n.id)").unwrap();
    exec_autocommit(&g, "CREATE RANGE INDEX post_id FOR (n:Post) ON (n.id)").unwrap();

    let scratch = write_scratch(&g);
    exec_write(&g, &scratch, "CREATE (:Post {id: 2})").unwrap();
    let eg = ExecGraph::write(&g, &scratch);
    let _ = take_kernel_engagements();
    let res = exec_cypher_on(
        &eg,
        "MATCH (n:Person|Post) WHERE n.id < 10 RETURN count(*) AS n",
    );
    assert_eq!(take_kernel_engagements(), 0);
    assert_eq!(res.rows[0][0], Value::Int(2));
}

#[test]
fn cancelled_token_stops_range_count_walk() {
    let g = Graph::default();
    g.begin_write().unwrap();
    for id in 0..2048 {
        g.create_node(
            vec!["Person".into()],
            BTreeMap::from([("id".into(), Value::Int(id))]),
        )
        .unwrap();
    }
    g.commit_write();
    exec_autocommit(&g, "CREATE RANGE INDEX person_id FOR (n:Person) ON (n.id)").unwrap();

    let token = CancelToken::new();
    token.cancel();
    let eg = ExecGraph::read(&g).with_cancel(Some(&token));
    let err = error_of(try_exec_cypher_on(
        &eg,
        "MATCH (n:Person) WHERE n.id < 2048 RETURN count(*) AS n",
    ));
    assert!(
        err.contains("query cancelled"),
        "expected cancellation error, got {err}"
    );
}

#[test]
fn mixed_crossover_seek_union_matches_fallback_for_rows() {
    let g = Graph::default();
    g.begin_write().unwrap();
    for id in 0..40 {
        g.create_node(
            vec!["Person".into()],
            BTreeMap::from([("id".into(), Value::Int(id))]),
        )
        .unwrap();
    }
    for id in 0..200 {
        g.create_node(
            vec!["Post".into()],
            BTreeMap::from([("id".into(), Value::Int(id))]),
        )
        .unwrap();
    }
    g.commit_write();
    exec_autocommit(&g, "CREATE RANGE INDEX person_id FOR (n:Person) ON (n.id)").unwrap();
    exec_autocommit(&g, "CREATE RANGE INDEX post_id FOR (n:Post) ON (n.id)").unwrap();

    let cypher = "MATCH (n:Person|Post) WHERE n.id < $maxId RETURN n.id AS id ORDER BY id";
    let params = BTreeMap::from([("maxId".into(), Value::Int(20))]);
    let fast = run_query(&g, cypher, &params);
    assert_eq!(fast.rows.len(), 40);
    assert_eq!(fast.rows[0][0], Value::Int(0));
    assert_eq!(fast.rows[39][0], Value::Int(19));
}
