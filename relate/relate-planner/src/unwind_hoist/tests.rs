//! The hoist's shapes: the base form streams, the keep-list forms stay.

use relate_ir::{Clause, Expr};

use super::hoist_unwind_generators;

fn clauses(cypher: &str) -> Vec<Clause> {
    crate::query_of(cypher)
        .parts
        .into_iter()
        .next()
        .unwrap()
        .clauses
}

fn unwind_exprs(clauses: &[Clause]) -> Vec<&Expr> {
    clauses
        .iter()
        .filter_map(|c| match c {
            Clause::Unwind { expression, .. } => Some(expression),
            _ => None,
        })
        .collect()
}

fn is_range(e: &Expr) -> bool {
    matches!(e, Expr::Function { name, .. } if *name == *"range")
}

#[test]
fn with_bound_range_hoists_into_unwind() {
    let mut c = clauses("WITH range(1, 10) AS xs UNWIND xs AS i RETURN count(i)");
    hoist_unwind_generators(&mut c);
    assert!(
        !c.iter().any(|cl| matches!(cl, Clause::With { .. })),
        "the bare WITH drops with its one item: {c:?}"
    );
    let unwinds = unwind_exprs(&c);
    assert_eq!(unwinds.len(), 1);
    assert!(
        is_range(unwinds[0]),
        "the UNWIND reads the generator: {c:?}"
    );
}

#[test]
fn a_variable_used_elsewhere_keeps_its_list() {
    let mut c = clauses("WITH range(1, 10) AS xs UNWIND xs AS i RETURN i, size(xs)");
    hoist_unwind_generators(&mut c);
    let unwinds = unwind_exprs(&c);
    assert!(
        matches!(unwinds[0], Expr::Variable(_)),
        "the read in RETURN keeps the list: {c:?}"
    );
    assert!(c.iter().any(|cl| matches!(cl, Clause::With { .. })));
}

#[test]
fn several_unwinds_each_get_the_generator() {
    let mut c = clauses("WITH range(1, 10) AS xs UNWIND xs AS a UNWIND xs AS b RETURN a, b");
    hoist_unwind_generators(&mut c);
    let unwinds = unwind_exprs(&c);
    assert_eq!(unwinds.len(), 2);
    assert!(unwinds.iter().all(|e| is_range(e)), "{c:?}");
}

#[test]
fn a_volatile_generator_stays() {
    // rand() inside the list expression: never hoisted (REL8-2045).
    let mut c = clauses("WITH range(1, toInteger(rand() * 10)) AS xs UNWIND xs AS i RETURN i");
    hoist_unwind_generators(&mut c);
    let unwinds = unwind_exprs(&c);
    assert!(matches!(unwinds[0], Expr::Variable(_)), "{c:?}");
}

#[test]
fn a_row_reading_generator_stays() {
    let mut c = clauses("UNWIND range(1, 3) AS k WITH range(1, k) AS xs UNWIND xs AS i RETURN i");
    hoist_unwind_generators(&mut c);
    let unwinds = unwind_exprs(&c);
    assert!(matches!(unwinds[1], Expr::Variable(_)), "{c:?}");
}

#[test]
fn a_rebound_alias_ends_the_scan() {
    let mut c = clauses(
        "WITH range(1, 10) AS xs UNWIND xs AS i WITH i, [1, 2] AS xs UNWIND xs AS j RETURN i, j",
    );
    hoist_unwind_generators(&mut c);
    let unwinds = unwind_exprs(&c);
    assert!(is_range(unwinds[0]), "the first unwind hoists: {c:?}");
    assert!(
        matches!(unwinds[1], Expr::Variable(_)),
        "the rebound one stays: {c:?}"
    );
}

#[test]
fn a_with_where_reading_the_alias_stays() {
    let mut c = clauses("WITH range(1, 10) AS xs WHERE size(xs) > 1 UNWIND xs AS i RETURN i");
    hoist_unwind_generators(&mut c);
    let unwinds = unwind_exprs(&c);
    assert!(matches!(unwinds[0], Expr::Variable(_)), "{c:?}");
}

/// A `WITH` past the part's lead is a scope projection: dropping it would
/// re-expose the names it reset away. The single-item candidate past
/// position 0 keeps its clause and its list.
#[test]
fn a_non_leading_with_keeps_its_scope_reset() {
    let mut c = clauses("UNWIND [1] AS k WITH range(1, 3) AS xs UNWIND xs AS i RETURN count(i)");
    hoist_unwind_generators(&mut c);
    let unwinds = unwind_exprs(&c);
    assert!(
        matches!(unwinds[1], Expr::Variable(_)),
        "the scope reset survives: {c:?}"
    );
    assert!(c.iter().any(|cl| matches!(cl, Clause::With { .. })));
}

/// A `*` expansion past the binding reads every name in scope — the alias
/// included. The list stays.
#[test]
fn a_star_projection_keeps_its_list() {
    let mut c = clauses("WITH range(1, 10) AS xs UNWIND xs AS i RETURN *");
    hoist_unwind_generators(&mut c);
    let unwinds = unwind_exprs(&c);
    assert!(matches!(unwinds[0], Expr::Variable(_)), "{c:?}");
}
