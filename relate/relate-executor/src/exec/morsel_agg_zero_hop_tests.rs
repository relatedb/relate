//! Tests for the 0-hop range-indexed count fast path (`morsel_agg_zero_hop`).

use std::collections::BTreeMap;

use relate_core::{CancelToken, Value};

use crate::exec::kernels::{take_kernel_engagements, with_kernels_disabled};
use crate::exec::test_support::{
    error_of, exec_autocommit, exec_cypher_on, exec_write, try_exec_cypher_on,
    try_exec_cypher_params, write_scratch,
};
use crate::graph::test_support::seed_id_nodes;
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
    seed_id_nodes(&g, &["Person"], [10, 20, 100], &[]);
    seed_id_nodes(&g, &["Post"], [15, 200], &[]);
    seed_id_nodes(&g, &["Person", "Post"], [25, 150], &[]);
    seed_id_nodes(&g, &["Person", "Extra"], [6], &[]);
    seed_id_nodes(&g, &["Post", "Extra"], [7], &[]);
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
    seed_id_nodes(&g, &["A"], 10..30, &[]);
    seed_id_nodes(&g, &["Shared", "B"], [5], &[]);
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
    seed_id_nodes(&g, &["Person"], [1], &[]);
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
    seed_id_nodes(&g, &["Person"], 0..2048, &[]);
    g.commit_write();
    exec_autocommit(&g, "CREATE RANGE INDEX person_id FOR (n:Person) ON (n.id)").unwrap();

    // Keep the window under ADR-0493's 25% crossover (400 / 2048 = 19.5%) and
    // verify the uncancelled query engages the range-count fold first.
    let cypher = "MATCH (n:Person) WHERE n.id < 400 RETURN count(*) AS n";
    let _ = take_kernel_engagements();
    assert_eq!(count_scalar(&g, cypher, &BTreeMap::new()), 400);
    assert_eq!(take_kernel_engagements(), 1);

    let token = CancelToken::new();
    token.cancel();
    let eg = ExecGraph::read(&g).with_cancel(Some(&token));
    let err = error_of(try_exec_cypher_on(&eg, cypher));
    assert!(
        err.contains("query cancelled"),
        "expected cancellation error, got {err}"
    );
}

#[test]
fn broad_window_above_crossover_declines_to_streaming_pipeline() {
    let g = Graph::default();
    g.begin_write().unwrap();
    seed_id_nodes(&g, &["Person"], 0..500, &[]);
    g.commit_write();
    exec_autocommit(&g, "CREATE RANGE INDEX person_id FOR (n:Person) ON (n.id)").unwrap();

    let _ = take_kernel_engagements();
    let count = count_scalar(
        &g,
        "MATCH (n:Person) WHERE n.id >= 0 RETURN count(*) AS n",
        &BTreeMap::new(),
    );
    assert_eq!(
        take_kernel_engagements(),
        0,
        "broad window above ADR-0493 crossover must decline to streaming pipeline"
    );
    assert_eq!(count, 500);
}
