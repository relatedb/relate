//! REL8-2651 (ADR-0766): the fused-chain memory contract. A `RETURN … NEXT`
//! boundary lowers to a `WITH`, so a stage that carries node values into a
//! folding stage fits whatever budget the equivalent `WITH` fits, and a
//! stage that must hold its rows refuses with the typed capacity error.
//! Every statement here fuses at lowering; the unfused stage walk (a stage
//! without `RETURN`) is covered by the sibling `NEXT` suites.

use relate_core::Value;

use super::test_support::{assert_expression_cap, count_of, exec_autocommit, try_exec_cypher};
use crate::graph::Graph;

/// Under a cap the `WITH` form fits, `RETURN a, c NEXT RETURN count(*)`
/// must fit too: the boundary is a fold, not a held container.
const CAP: u64 = 4 << 20;
const NODES: usize = 100;

fn graph_with_cap(cap: u64) -> Graph {
    let mut g = Graph::default();
    g.configure_expression_memory_limit(Some(cap));
    exec_autocommit(
        &g,
        &format!(
            "UNWIND range(1, {NODES}) AS i CREATE (:P {{i: i, x: i % 37, y: i % 53, s: 'padding-padding-padding'}})"
        ),
    )
    .unwrap();
    g
}

fn count(g: &Graph, query: &str) -> Result<i64, relate_core::Error> {
    Ok(count_of(&try_exec_cypher(g, query)?))
}

#[test]
fn next_over_a_folding_stage_fits_where_with_fits() {
    let g = graph_with_cap(CAP);
    let want = (NODES * NODES) as i64;
    assert_eq!(
        count(&g, "MATCH (a:P), (c:P) WITH a, c RETURN count(*) AS n").unwrap(),
        want,
        "the WITH form is the baseline"
    );
    assert_eq!(
        count(
            &g,
            "MATCH (a:P), (c:P) RETURN a, c NEXT RETURN count(*) AS n"
        )
        .unwrap(),
        want
    );
}

/// A stage that must hold its rows (the second stage returns them) keeps
/// refusing with the typed capacity error, never a panic.
#[test]
fn a_non_folding_next_stage_still_refuses_cleanly() {
    let g = graph_with_cap(CAP / 64);
    let err = try_exec_cypher(&g, "MATCH (a:P), (c:P) RETURN a, c NEXT RETURN a, c")
        .err()
        .expect("holding every row exceeds the cap");
    assert_expression_cap(&err, CAP / 64);
}

/// A write in the next stage never feeds the previous stage's scan: the
/// fused chain answers what the sequential stages did.
#[test]
fn a_next_stage_write_does_not_feed_the_earlier_scan() {
    let g = graph_with_cap(CAP);
    exec_autocommit(&g, "MATCH (p:P) RETURN p NEXT CREATE (:P {i: -1})").unwrap();
    assert_eq!(
        count(&g, "MATCH (p:P) RETURN count(*) AS n").unwrap(),
        2 * NODES as i64,
        "one new node per original row, none per new row"
    );
    exec_autocommit(&g, "MATCH (p:P {i: -1}) RETURN p NEXT SET p.i = -2").unwrap();
    assert_eq!(
        count(&g, "MATCH (p:P {i: -2}) RETURN count(*) AS n").unwrap(),
        NODES as i64
    );
}

/// A fused boundary that opens a `CALL` body sits where the importing-`WITH`
/// rules read the leading clause; every spelling of the body must keep
/// answering what the two stages did.
#[test]
fn a_fused_boundary_leading_a_call_body_answers_as_two_stages() {
    let g = Graph::default();
    for body in [
        "RETURN x AS y NEXT RETURN y + 1 AS b",
        "RETURN x + 1 AS y NEXT RETURN y AS b",
        "RETURN 1 AS a NEXT RETURN a + x AS b",
    ] {
        let query = format!("WITH 1 AS x CALL (x) {{ {body} }} RETURN b");
        let result = try_exec_cypher(&g, &query).unwrap_or_else(|e| panic!("{body}: {e}"));
        assert_eq!(result.rows, vec![vec![Value::Int(2)]], "{body}");
    }
}

/// An unaliased expression before `NEXT` keeps the planner's refusal: the
/// boundary stays a stage rather than fabricating the alias.
#[test]
fn an_unaliased_expression_before_next_is_still_refused() {
    let g = graph_with_cap(CAP);
    let err = try_exec_cypher(&g, "MATCH (p:P) RETURN p.i NEXT RETURN 1 AS n")
        .err()
        .expect("the unaliased expression is refused");
    assert!(err.to_string().contains("must use AS"), "{err}");
}

/// A subquery-expression body keeps its stage boundary: the planner's
/// mid-chain shadowing rule (42N07) reads each stage's export, so a
/// `RETURN a … NEXT` that re-projects an imported name is still refused.
#[test]
fn a_subquery_expression_body_keeps_its_shadowing_refusal() {
    let g = Graph::default();
    for body in [
        "EXISTS { RETURN a, 2 AS b NEXT RETURN 1 AS c }",
        "COLLECT { RETURN a, 2 AS b NEXT RETURN b AS c }",
    ] {
        let err = try_exec_cypher(&g, &format!("WITH 1 AS a RETURN {body} AS e"))
            .err()
            .unwrap_or_else(|| panic!("{body} must be refused"));
        assert!(
            err.to_string().contains("VariableShadowing"),
            "{body}: {err}"
        );
    }
}

/// `RETURN *` with nothing in scope keeps the planner's refusal across a
/// `NEXT` boundary.
#[test]
fn a_star_return_with_nothing_in_scope_is_still_refused_before_next() {
    let g = Graph::default();
    let err = try_exec_cypher(&g, "RETURN * NEXT RETURN 1 AS x")
        .err()
        .expect("RETURN * with no variables is refused");
    assert!(err.to_string().contains("NoVariablesInScope"), "{err}");
}
