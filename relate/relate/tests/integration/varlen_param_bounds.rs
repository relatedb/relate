//! A parameter as a variable-length hop bound (ADR-0869, preview
//! `varlen-param-bounds`): the plan is the literal spelling's plan, the bound
//! is validated like a `LIMIT` operand, and a statement carrying one never
//! enters the plan cache.

use std::collections::BTreeMap;

use crate::common;
use common::fixtures::gated_connection;
use common::plan::{operators, plan};
use common::rows::{err_text, run_with_params, scalar_one};
use common::values::params;
use relate::{PlanCacheOutcome, PreviewFeature, Value};

/// A four-node chain `(:A)-[:R]->(:B)-[:R]->(:C)-[:R]->(:D)`.
fn chain() -> relate::Connection {
    let mut conn = gated_connection(&[PreviewFeature::VarlenParamBounds]);
    common::rows::run(&mut conn, "CREATE (:A)-[:R]->(:B)-[:R]->(:C)-[:R]->(:D)");
    conn
}

fn reach(conn: &mut relate::Connection, bound: &str, n: Value) -> Value {
    let query = format!("MATCH (:A)-[:R*{bound}]->(b) RETURN count(b) AS c");
    common::rows::row_with_params(conn, &query, params(&[("n", n)])).remove(0)
}

#[test]
fn a_parameter_bound_walks_as_far_as_the_value_says() {
    let mut conn = chain();
    for (n, expected) in [(0, 0), (1, 1), (2, 2), (3, 3), (10, 3)] {
        assert_eq!(
            reach(&mut conn, "1..$n", Value::Int(n)),
            Value::Int(expected),
            "*1..$n with n = {n}"
        );
    }
    // `*$n` is exactly n hops; `*$n..` and `*..$n` fill the open end.
    assert_eq!(reach(&mut conn, "$n", Value::Int(2)), Value::Int(1));
    assert_eq!(reach(&mut conn, "$n..", Value::Int(2)), Value::Int(2));
    assert_eq!(reach(&mut conn, "..$n", Value::Int(2)), Value::Int(2));
}

#[test]
fn a_two_parameter_range_resolves_both_bounds() {
    let mut conn = chain();
    let query = "MATCH (:A)-[:R*$lo..$hi]->(b) RETURN count(b) AS c";
    let both = params(&[("lo", Value::Int(2)), ("hi", Value::Int(3))]);
    let result = run_with_params(&mut conn, query, both);
    assert_eq!(common::rows::first_column(&result), vec![Value::Int(2)]);
}

/// PROFILE plan-shape (ADR-0869): the parameter and literal spellings of one
/// bound land on the same operator tree, across the syntactic perturbations,
/// and neither declines to the per-row walker.
#[test]
fn parameter_and_literal_bounds_share_one_plan_shape() {
    let mut conn = chain();
    for (literal, parameter) in [
        (
            "MATCH (a:A)-[:R*1..3]->(b) RETURN count(b) AS c",
            "MATCH (a:A)-[:R*1..$n]->(b) RETURN count(b) AS c",
        ),
        (
            "MATCH (a:A)-[:R*3]->(b) RETURN count(b) AS c",
            "MATCH (a:A)-[:R*$n]->(b) RETURN count(b) AS c",
        ),
        // Reversed direction.
        (
            "MATCH (b)<-[:R*1..3]-(a:A) RETURN count(b) AS c",
            "MATCH (b)<-[:R*1..$n]-(a:A) RETURN count(b) AS c",
        ),
        // Clause WHERE.
        (
            "MATCH (a)-[:R*1..3]->(b) WHERE a:A RETURN count(b) AS c",
            "MATCH (a)-[:R*1..$n]->(b) WHERE a:A RETURN count(b) AS c",
        ),
    ] {
        let literal_run =
            run_with_params(&mut conn, &format!("PROFILE {literal}"), BTreeMap::new());
        let parameter_run = run_with_params(
            &mut conn,
            &format!("PROFILE {parameter}"),
            params(&[("n", Value::Int(3))]),
        );
        assert_eq!(
            operators(plan(&parameter_run)),
            operators(plan(&literal_run)),
            "{parameter}"
        );
        assert!(
            operators(plan(&parameter_run)).contains(&"Expand"),
            "{parameter}: the bound lands on the Expand operator"
        );
        assert_eq!(
            common::rows::first_column(&parameter_run),
            common::rows::first_column(&literal_run),
            "{parameter}"
        );
    }
}

#[test]
fn a_statement_with_a_parameter_bound_never_enters_the_plan_cache() {
    let mut conn = chain();
    let query = "MATCH (:A)-[:R*1..$n]->(b) RETURN count(b) AS c";
    // Same text, different bounds: every run compiles fresh and answers for
    // its own bound — a cached plan would serve the first bound to the rest.
    for (n, expected) in [(1, 1), (3, 3), (1, 1), (2, 2)] {
        let result = run_with_params(&mut conn, query, params(&[("n", Value::Int(n))]));
        assert_eq!(result.plan_cache(), PlanCacheOutcome::Miss, "n = {n}");
        assert_eq!(
            common::rows::first_column(&result),
            vec![Value::Int(expected)],
            "n = {n}"
        );
    }
}

#[test]
fn an_unusable_bound_is_a_typed_error_before_any_traversal() {
    let mut conn = chain();
    let query = "MATCH (:A)-[:R*1..$n]->(b) RETURN count(b) AS c";
    for (n, needle) in [
        (Value::Null, "InvalidArgumentType"),
        (Value::Int(-1), "NegativeIntegerArgument"),
        (Value::Float(1.5), "InvalidArgumentType"),
        (Value::String("3".into()), "InvalidArgumentType"),
        (Value::Bool(true), "InvalidArgumentType"),
        (Value::Int(i64::from(u32::MAX) + 1), "IntegerOverflow"),
        // Above the traversal-depth cap, the error an equal literal gets.
        (Value::Int(1_000_000), "TraversalDepthExceeded"),
    ] {
        let rendered = err_text(conn.query_with_params(query, params(&[("n", n.clone())])));
        assert!(rendered.contains(needle), "{n:?}: {rendered}");
    }
    let rendered = err_text(conn.query(query));
    assert!(rendered.contains("ParameterMissing"), "{rendered}");
}

#[test]
fn a_parameter_bound_keeps_its_floor_refusal_without_the_opt_in() {
    let mut conn = common::fixtures::connection();
    let rendered = err_text(conn.query_with_params(
        "MATCH (:A)-[:R*1..$n]->(b) RETURN count(b) AS c",
        params(&[("n", Value::Int(2))]),
    ));
    assert!(rendered.contains("InvalidParameterUse"), "{rendered}");
    // Literals are unaffected by the gate.
    assert_eq!(
        scalar_one(&mut conn, "MATCH (:A)-[:R*1..2]->(b) RETURN count(b)"),
        Value::Int(0)
    );
}
