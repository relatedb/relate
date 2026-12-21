//! Tests for `match_cap` non-deterministic `SKIP`/`LIMIT` bound handling.

use std::collections::BTreeMap;

use relate_core::Value;
use relate_ir::Clause;

use super::match_cap::{distinct_limit_cap, match_limit_cap};
use super::test_support::{clauses_of, exec_cypher, Builder};
use crate::overlay::ExecGraph;

fn ten_node_graph() -> crate::graph::Graph {
    let b = Builder::new();
    for i in 0..10_i64 {
        b.prop_node(&format!("n{i}"), &["N"], &[("i", Value::Int(i))]);
    }
    b.done()
}

/// REL8-3911: `SKIP` / `LIMIT` containing `rand()` must be evaluated once by
/// the projection clause, not once by a pre-projection `MATCH` cap and a
/// second time by `WITH`/`RETURN` (which dropped all rows whenever the second
/// `SKIP` exceeded the first).
#[test]
fn rand_skip_limit_evaluates_once_and_never_returns_empty() {
    let g = ten_node_graph();

    let with_query = "MATCH (n) WITH n SKIP toInteger(rand() * 10) LIMIT 1 RETURN count(*) AS c";
    for run in 0..200 {
        let res = exec_cypher(&g, with_query);
        assert_eq!(
            res.rows,
            vec![vec![Value::Int(1)]],
            "run {run}: WITH SKIP rand() LIMIT 1 over 10 nodes must always yield 1 row"
        );
    }

    let return_query = "MATCH (n) RETURN n.i AS i SKIP toInteger(rand() * 10) LIMIT 1";
    for run in 0..200 {
        let res = exec_cypher(&g, return_query);
        assert_eq!(
            res.rows.len(),
            1,
            "run {run}: RETURN SKIP rand() LIMIT 1 over 10 nodes must always yield 1 row"
        );
    }

    let both_rand =
        "MATCH (n) WITH n SKIP toInteger(rand() * 5) LIMIT toInteger(rand() * 5) + 1 RETURN count(*) AS c";
    for run in 0..100 {
        let res = exec_cypher(&g, both_rand);
        let count = match res.rows.as_slice() {
            [row] => match row.as_slice() {
                [Value::Int(c)] => *c,
                other => panic!("unexpected row {other:?}"),
            },
            other => panic!("unexpected rows {other:?}"),
        };
        assert!(
            (1..=5).contains(&count),
            "run {run}: expected 1..=5 rows, got {count}"
        );
    }
}

/// Direct gate contract: `match_limit_cap` and `distinct_limit_cap` decline
/// volatile `SKIP`/`LIMIT` bounds while keeping row-invariant bounds eligible.
#[test]
fn match_caps_decline_volatile_skip_and_limit_bounds() {
    let g = ten_node_graph();
    let view = ExecGraph::read(&g);
    let params = BTreeMap::from([("k".to_string(), Value::Int(2))]);

    for (cypher, expect_cap) in [
        (
            "MATCH (n) WITH n SKIP toInteger(rand() * 10) LIMIT 1 RETURN n",
            false,
        ),
        (
            "MATCH (n) RETURN n SKIP toInteger(rand() * 10) LIMIT 1",
            false,
        ),
        ("MATCH (n) RETURN n LIMIT toInteger(rand() * 5) + 1", false),
        ("MATCH (n) WITH n SKIP 2 LIMIT 1 RETURN n", true),
        ("MATCH (n) RETURN n LIMIT $k", true),
    ] {
        let clauses = clauses_of(cypher);
        let Clause::Match {
            patterns,
            where_clause,
            ..
        } = &clauses[0]
        else {
            panic!("expected leading MATCH: {cypher}");
        };
        let cap = match_limit_cap(
            &clauses[1..],
            patterns,
            where_clause.as_ref(),
            &view,
            &params,
            None,
        )
        .expect("cap gate");
        assert_eq!(cap.is_some(), expect_cap, "{cypher}");
    }

    for (cypher, expect_cap) in [
        (
            "MATCH (n:N) WITH DISTINCT n.i AS k LIMIT toInteger(rand() * 5) + 1 RETURN k",
            false,
        ),
        ("MATCH (n:N) WITH DISTINCT n.i AS k LIMIT 2 RETURN k", true),
    ] {
        let clauses = clauses_of(cypher);
        let cap = distinct_limit_cap(&clauses[1..], &view, &params).expect("distinct cap gate");
        assert_eq!(cap.is_some(), expect_cap, "{cypher}");
    }
}
