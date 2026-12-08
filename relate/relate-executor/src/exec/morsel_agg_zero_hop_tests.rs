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

#[test]
fn parallel_zero_hop_grouped_pokec_q03_q10_and_multi_agg_parity() {
    use crate::exec::test_support::Builder;

    let b = Builder::new();
    // 5,000 :User nodes (> parallel threshold) with gender, registration, age, and NULLs.
    for i in 0..5_000 {
        let gender = match i % 5 {
            0 => Value::Null,
            1 | 2 => Value::Int(0),
            _ => Value::Int(1),
        };
        let reg = match i % 4 {
            0 => Value::Null,
            1 => Value::String("2008-03-14".into()),
            2 => Value::String("2009-11-01".into()),
            _ => Value::String("2010-05-22".into()),
        };
        let age = if i % 7 == 0 {
            Value::Null
        } else {
            Value::Int((i % 60) as i64)
        };
        b.prop_node(
            &format!("u{i}"),
            &["User"],
            &[("gender", gender), ("registration", reg), ("age", age)],
        );
    }
    let g = b.done();

    let queries = [
        // Pokec q03: NodeProp key + NodeBytecode IS NOT NULL filter + count(*)
        "MATCH (u:User) WHERE u.gender IS NOT NULL \
         RETURN u.gender AS gender, count(*) AS users ORDER BY gender",
        // Pokec q10: Expr key (substring) + NodeBytecode IS NOT NULL filter + count(*)
        "MATCH (u:User) WHERE u.registration IS NOT NULL \
         RETURN substring(u.registration, 0, 4) AS year, count(*) AS users ORDER BY year",
        // Multi-key + NULL group + sum/avg/min/max/count
        "MATCH (u:User) \
         RETURN u.gender AS g, substring(u.registration, 0, 4) AS y, \
                count(*) AS c, count(u.age) AS ca, sum(u.age) AS sa, \
                avg(u.age) AS aa, min(u.age) AS mina, max(u.age) AS maxa \
         ORDER BY g, y",
        // Ungrouped non-count aggregates
        "MATCH (u:User) WHERE u.age IS NOT NULL \
         RETURN count(*) AS c, sum(u.age) AS s, min(u.age) AS lo, max(u.age) AS hi",
    ];

    for q in queries {
        let serial = relate_core::with_query_threads(1, || run_query(&g, q, &BTreeMap::new()));
        let parallel = crate::exec::parallel_budget::with_min_parallel_work_units(1, || {
            relate_core::with_query_threads(4, || run_query(&g, q, &BTreeMap::new()))
        });
        assert_eq!(
            parallel.rows, serial.rows,
            "serial vs parallel mismatch on: {q}"
        );
    }

    // Verify exact Pokec q03 counts: 5000 nodes -> 1000 NULL, 2000 gender=0, 2000 gender=1.
    let q03 = crate::exec::parallel_budget::with_min_parallel_work_units(1, || {
        relate_core::with_query_threads(4, || run_query(&g, queries[0], &BTreeMap::new()))
    });
    assert_eq!(
        q03.rows,
        vec![
            vec![Value::Int(0), Value::Int(2000)],
            vec![Value::Int(1), Value::Int(2000)],
        ]
    );

    // Verify exact Pokec q10 counts: 5000 nodes -> 1250 each for 2008, 2009, 2010.
    let q10 = crate::exec::parallel_budget::with_min_parallel_work_units(1, || {
        relate_core::with_query_threads(4, || run_query(&g, queries[1], &BTreeMap::new()))
    });
    assert_eq!(
        q10.rows,
        vec![
            vec![Value::String("2008".into()), Value::Int(1250)],
            vec![Value::String("2009".into()), Value::Int(1250)],
            vec![Value::String("2010".into()), Value::Int(1250)],
        ]
    );

    // Verify cancellation stops parallel grouped scan cleanly.
    let token = CancelToken::new();
    token.cancel();
    let eg = ExecGraph::read(&g).with_cancel(Some(&token));
    let err = crate::exec::parallel_budget::with_min_parallel_work_units(1, || {
        relate_core::with_query_threads(4, || error_of(try_exec_cypher_on(&eg, queries[0])))
    });
    assert!(
        err.contains("query cancelled"),
        "expected cancellation error, got {err}"
    );
}
