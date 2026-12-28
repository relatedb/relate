//! Unit pins for `agg::leaves::subquery`: clause-by-clause local scope tracking inside
//! `EXISTS`/`COUNT`/`COLLECT` subquery bodies and the [`SubqueryScopeMode`]
//! distinction between explicit `GROUP BY` and implicit grouping.

use relate_ir::body_descent_fixtures::{body, return_clause};
use relate_ir::{
    BinaryOp, Clause, Direction, MatchMode, NodePattern, PathPattern, PatternElement, RelPattern,
    SubqueryOrigin, WithOrigin,
};

use super::*;

fn named_node(name: &str) -> NodePattern {
    NodePattern {
        variable: Some(name.into()),
        ..NodePattern::anonymous()
    }
}

fn match_clause(pattern: PathPattern) -> Clause {
    Clause::Match {
        optional: false,
        match_mode: MatchMode::default(),
        patterns: vec![pattern],
        where_clause: None,
        using_index: Vec::new(),
        using_join: Vec::new(),
        search: None,
    }
}

fn match_node(name: &str) -> Clause {
    let node = named_node(name);
    match_clause(PathPattern {
        elements: vec![PatternElement::Node(node.clone())],
        nodes: vec![node],
        ..Default::default()
    })
}

/// `MATCH (a)-[:R]-(b)`: the pattern shape a pattern comprehension's
/// synthesized body carries (ADR-0685), with `b` naming an outer row
/// variable the comprehension joins.
fn match_join(a: &str, b: &str) -> Clause {
    let (first, second) = (named_node(a), named_node(b));
    let mut rel = RelPattern::anonymous();
    rel.direction = Direction::Both;
    match_clause(PathPattern {
        elements: vec![
            PatternElement::Node(first.clone()),
            PatternElement::Relationship(rel.clone()),
            PatternElement::Node(second.clone()),
        ],
        nodes: vec![first, second],
        rels: vec![rel],
        ..Default::default()
    })
}

/// The `collect { MATCH (g)-[:R]-(n) RETURN 1 }` body a pattern
/// comprehension `[(g)-[:R]-(n) | 1]` lowers to (ADR-0685), with the
/// origin deciding whether its pattern joins outer names.
fn joining_body(name: &str, origin: SubqueryOrigin) -> Expr {
    Expr::CollectSubquery {
        query: body(vec![
            match_join("g", name),
            return_clause(vec![item(Expr::Int(1))]),
        ]),
        origin,
    }
}

/// [`joining_body`] with the comprehension origin whose pattern joins
/// outer names.
fn comprehension_joining(name: &str) -> Expr {
    joining_body(name, SubqueryOrigin::Comprehension { path_shadow: None })
}

#[test]
fn subquery_with_where_keeps_local_pre_projection_bindings_until_after_where() {
    // `COUNT { MATCH (b) WITH b.p AS y WHERE b.q > 1 RETURN y }`
    // Under explicit GROUP BY a, `MATCH (b)` binds `b` locally; `WHERE b.q > 1`
    // must still see local `b` (not mistake it for outer `b`) before `WITH`
    // replaces local scope with `y`.
    let subquery = body(vec![
        match_node("b"),
        Clause::With {
            distinct: false,
            items: vec![item_as(prop("b", "p"), "y")],
            group_by: relate_ir::GroupBy::Infer,
            order: Vec::new(),
            skip: None,
            limit: None,
            where_clause: Some(binary(BinaryOp::Gt, prop("b", "q"), Expr::Int(1))),
            origin: WithOrigin::Explicit,
        },
        return_clause(vec![item(var("y"))]),
    ]);
    let outer: crate::binding::Env = ["a", "b"].into_iter().map(scope_binding).collect();
    let key_a = var("a");
    check_item_grouping(
        &Expr::CountSubquery {
            query: subquery,
            origin: SubqueryOrigin::Subquery,
        },
        &[&key_a],
        &Imports::new(),
        &outer,
        SubqueryScopeMode::Explicit,
    )
    .expect("WITH ... WHERE in subquery sees local pre-projection `b`");
}

#[test]
fn subquery_scope_mode_distinguishes_explicit_and_implicit_grouping() {
    let outer: crate::binding::Env = ["a", "n"].into_iter().map(scope_binding).collect();

    // `COLLECT { MATCH (n) RETURN n }`: `n` is a pattern anchor inside the subquery.
    let collect_match_n = Expr::CollectSubquery {
        query: body(vec![match_node("n"), return_clause(vec![item(var("n"))])]),
        origin: SubqueryOrigin::Subquery,
    };

    // Under explicit GROUP BY (), `MATCH (n)` binds `n` fresh locally.
    check_item_grouping(
        &collect_match_n,
        &[],
        &Imports::new(),
        &outer,
        SubqueryScopeMode::Explicit,
    )
    .expect("explicit GROUP BY treats subquery pattern anchors as fresh bindings");

    // Under implicit grouping, `MATCH (n)` correlates with outer `n` and is rejected.
    let err = check_item_grouping(
        &collect_match_n,
        &[],
        &Imports::new(),
        &outer,
        SubqueryScopeMode::Implicit,
    )
    .expect_err("implicit grouping rejects correlated pattern anchor outside grouping keys");
    assert!(
        err.to_string().contains("must be a grouping key"),
        "got: {err}"
    );

    // `COUNT { RETURN a.p }`: inset property `a.p` matches `GROUP BY a.p` under
    // explicit grouping, but reads outer `a` (not `a.p`) under implicit grouping.
    let count_ap = Expr::CountSubquery {
        query: body(vec![return_clause(vec![item(prop("a", "p"))])]),
        origin: SubqueryOrigin::Subquery,
    };
    let key_ap = prop("a", "p");
    check_item_grouping(
        &count_ap,
        &[&key_ap],
        &Imports::new(),
        &outer,
        SubqueryScopeMode::Explicit,
    )
    .expect("explicit GROUP BY allows inset property grouping key inside subquery");

    let err = check_item_grouping(
        &count_ap,
        &[&key_ap],
        &Imports::new(),
        &outer,
        SubqueryScopeMode::Implicit,
    )
    .expect_err("implicit grouping rejects non-grouping outer variable `a` inside subquery");
    assert!(
        err.to_string().contains("must be a grouping key"),
        "got: {err}"
    );
}

/// [`check_item_grouping`] under explicit `GROUP BY` with empty imports;
/// the callers supply the outer scope their case reads.
fn explicit_grouping(expr: &Expr, keys: &[&Expr], outer: &crate::binding::Env) -> Result<()> {
    check_item_grouping(
        expr,
        keys,
        &Imports::new(),
        outer,
        SubqueryScopeMode::Explicit,
    )
}

/// A joined outer scope: `n` is an incoming row variable the
/// comprehension's pattern names.
fn joined_outer() -> crate::binding::Env {
    ["n"].into_iter().map(scope_binding).collect()
}

/// `count(*) + expr`: the aggregating item shape whose non-aggregating
/// half `expr` a joined comprehension anchor reads through.
fn aggregating_with(expr: Expr) -> Expr {
    binary(BinaryOp::Add, Expr::CountStar, expr)
}

/// A pattern comprehension's body joins every outer name its pattern
/// mentions (ADR-0685), so inside an aggregating item under explicit
/// `GROUP BY ()` the joined anchor reads the enclosing row and no key
/// covers it.
#[test]
fn explicit_grouping_rejects_an_uncovered_joined_anchor() {
    let item = aggregating_with(comprehension_joining("n"));
    let err = explicit_grouping(&item, &[], &joined_outer())
        .expect_err("explicit GROUP BY rejects a joined comprehension anchor no key covers");
    assert!(
        err.to_string().contains("non-grouping sub-expression `n`"),
        "got: {err}"
    );
}

/// Inside an aggregating item under explicit `GROUP BY n`, the joined
/// anchor is the bare-variable key itself.
#[test]
fn explicit_grouping_allows_a_joined_anchor_that_is_the_bare_variable_key() {
    let item = aggregating_with(comprehension_joining("n"));
    let key_n = var("n");
    explicit_grouping(&item, &[&key_n], &joined_outer())
        .expect("explicit GROUP BY allows a joined comprehension anchor that is the key");
}

/// A complex key naming no variable covers nothing the anchor reads:
/// the comprehension repeated inside an aggregating item is an implicit
/// grouping expression however exactly it restates the key.
#[test]
fn a_complex_grouping_key_covers_no_joined_anchor() {
    let item = aggregating_with(comprehension_joining("n"));
    let key = comprehension_joining("n");
    let err = explicit_grouping(&item, &[&key], &joined_outer())
        .expect_err("a complex key does not make a joined anchor a grouping key");
    assert!(
        err.to_string().contains("non-grouping sub-expression `n`"),
        "got: {err}"
    );
}

/// The user-written body spelling keeps its pinned behavior inside an
/// aggregating item: the same body under the other origin binds `n`
/// fresh under explicit `GROUP BY`, reading nothing of the enclosing
/// row.
#[test]
fn a_user_written_body_binds_its_anchors_fresh_under_explicit_grouping() {
    let item = aggregating_with(joining_body("n", SubqueryOrigin::Subquery));
    explicit_grouping(&item, &[], &joined_outer())
        .expect("a user-written body binds its pattern anchors fresh under explicit GROUP BY");
}

/// A non-aggregating item's comprehension evaluates per group with its
/// anchors unbound: the anchors read nothing of the enclosing row, with
/// no key and with a complex key alike — only the item's inset
/// expression reads (the map expression, the `WHERE`) still answer to
/// the grouping keys.
#[test]
fn a_non_aggregating_items_comprehension_binds_its_anchors_fresh() {
    explicit_grouping(&comprehension_joining("n"), &[], &joined_outer())
        .expect("a non-aggregating item's comprehension anchors read nothing of the row");
    let key = comprehension_joining("n");
    explicit_grouping(&comprehension_joining("n"), &[&key], &joined_outer())
        .expect("a complex key is irrelevant to a non-aggregating item's comprehension anchors");
}
