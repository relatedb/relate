//! A builtin call resolves against the registry once per call node, not once
//! per row (REL8-3251): every row of a statement sees the same function, so
//! the node's memo answers after the first evaluation. These tests pin that
//! the memo changes nothing a caller can see — every spelling of a name
//! answers the same on every row, a cached plan answers the same on re-run,
//! the call errors keep their text — and that the call's plan shape does not
//! depend on how the statement is written.

use crate::common;
use common::plan::{operators, plan};
use common::rows::{err_text, first_column_ints, run, run_with_params};
use common::values::params;
use relate::Value;

fn people() -> relate::Connection {
    let mut conn = common::fixtures::connection();
    run(
        &mut conn,
        "UNWIND range(1, 50) AS i CREATE (:P {i: i, name: 'Name' + toString(i)})",
    );
    conn
}

#[test]
fn every_spelling_of_a_builtin_answers_alike_on_every_row() {
    let mut conn = people();
    let result = run(
        &mut conn,
        "MATCH (n:P) RETURN id(n) AS a, ID(n) AS b, Id(n) AS c, \
         toUpper(n.name) AS u, TOUPPER(n.name) AS v, toupper(n.name) AS w",
    );
    assert_eq!(result.rows.len(), 50);
    for row in &result.rows {
        assert_eq!(row[0], row[1]);
        assert_eq!(row[0], row[2]);
        assert_eq!(row[3], row[4]);
        assert_eq!(row[3], row[5]);
        assert!(matches!(row[3], Value::String(_)), "{row:?}");
    }
}

#[test]
fn id_and_element_id_agree_across_rows() {
    let mut conn = people();
    let ids = run(&mut conn, "MATCH (n:P) RETURN id(n) ORDER BY id(n)");
    let ints = first_column_ints(&ids);
    assert_eq!(ints.len(), 50);
    assert!(ints.windows(2).all(|pair| pair[0] < pair[1]), "{ints:?}");
    let distinct = run(
        &mut conn,
        "MATCH (n:P) RETURN count(DISTINCT elementId(n)) AS e, count(DISTINCT id(n)) AS i",
    );
    assert_eq!(distinct.rows, vec![vec![Value::Int(50), Value::Int(50)]]);
}

#[test]
fn a_cached_plan_answers_the_same_on_rerun() {
    let mut conn = people();
    let query = "MATCH (n:P) WHERE n.i > $min RETURN sum(size(toString(n.i))) AS s";
    let first = run_with_params(&mut conn, query, params(&[("min", Value::Int(9))]));
    let second = run_with_params(&mut conn, query, params(&[("min", Value::Int(9))]));
    let other = run_with_params(&mut conn, query, params(&[("min", Value::Int(0))]));
    assert_eq!(first.rows, second.rows);
    assert_eq!(first.rows, vec![vec![Value::Int(82)]]);
    assert_eq!(other.rows, vec![vec![Value::Int(91)]]);
}

#[test]
fn call_errors_keep_their_text_after_the_memo() {
    let mut conn = people();
    // The same node fails the same way on every evaluation: the miss and
    // the arity violation are decided on the node, not per row.
    for _ in 0..2 {
        let unknown = err_text(conn.query("MATCH (n:P) RETURN nope(n)"));
        assert!(unknown.contains("UnknownFunction"), "{unknown}");
        assert!(unknown.contains("nope"), "{unknown}");
        let arity = err_text(conn.query("MATCH (n:P) RETURN toUpper(n.name, 1)"));
        assert!(arity.contains("InvalidNumberOfArguments"), "{arity}");
    }
}

/// PROFILE plan shape: the call's operators do not depend on how the
/// statement spells its predicate, parameter, direction, or id function.
#[test]
fn the_call_plans_alike_across_syntactic_perturbations() {
    let mut conn = common::fixtures::connection();
    run(&mut conn, "CREATE (:A {k: 1})-[:R]->(:B {k: 2})");
    let literal = "PROFILE MATCH (a:A)-[:R]->(b:B) WHERE id(a) >= 0 RETURN max(id(b))";
    let perturbations = [
        "PROFILE MATCH (a:A)-[:R]->(b:B) WHERE id(a) >= $z RETURN max(id(b))",
        "PROFILE MATCH (b:B)<-[:R]-(a:A) WHERE id(a) >= 0 RETURN max(id(b))",
        "PROFILE MATCH (a:A)-[:R]->(b:B) WHERE ID(a) >= 0 RETURN max(ID(b))",
        "PROFILE MATCH (a:A)-[:R]->(b:B) WITH a, b WHERE id(a) >= 0 RETURN max(id(b))",
    ];
    let expected = {
        let result = run_with_params(&mut conn, literal, params(&[("z", Value::Int(0))]));
        operators(plan(&result))
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
    };
    for query in perturbations {
        let result = run_with_params(&mut conn, query, params(&[("z", Value::Int(0))]));
        let ops: Vec<String> = operators(plan(&result))
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(ops, expected, "{query}");
    }
    let id_form = run(&mut conn, "PROFILE MATCH (n:A) RETURN max(elementId(n))");
    let plain = run(&mut conn, "PROFILE MATCH (n:A) RETURN max(n.k)");
    assert_eq!(
        operators(plan(&id_form)),
        operators(plan(&plain)),
        "elementId() reads plan like a property read"
    );
}
