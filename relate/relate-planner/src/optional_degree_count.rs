//! Planner rewrite: fuse `MATCH (u:L) OPTIONAL MATCH (u)-[k:R]->(:T) WITH u, count(k) AS d`
//! into `MATCH (u:L) WITH u, COUNT { MATCH (u)-[k:R]->(:T) } AS d` (REL8-3358).
//!
//! When a row-free part starts with a single 0-hop node scan `MATCH (u:L)`
//! (guaranteeing every `u` row is distinct with multiplicity 1), followed
//! immediately by an `OPTIONAL MATCH` introducing fresh variable(s) (such as
//! `k`) and a `WITH` that groups by `u` and only consumes the optional
//! match via `count(opt_var)` (non-distinct), rewriting `count(opt_var)` to
//! `COUNT { MATCH ... }` eliminates both the full edge expansion and the
//! `O(|L|)` `GroupTable`, allowing `MATCH (u:L)` to stream in constant-size
//! morsel batches into downstream aggregation.

use std::collections::HashSet;
use std::convert::Infallible;

use relate_ir::{
    classify_aggregate, expr_vars, is_agg_call, is_agg_expr, map_projection_shorthand_names,
    AggregateKind, Clause, Expr, PathPattern, Query, SingleQuery, SubqueryOrigin,
};
use relate_names::SmallName;

/// Return the sole node variable `u` if `clause` is a non-optional 0-hop
/// single-node `MATCH (u:...) [WHERE ...]`.
fn single_unique_node_match_var(clause: &Clause) -> Option<SmallName> {
    let Clause::Match {
        optional: false,
        patterns,
        search: None,
        ..
    } = clause
    else {
        return None;
    };
    let [path] = patterns.as_slice() else {
        return None;
    };
    if path.has_path_name()
        || path.selector.is_some()
        || path.nodes.len() != 1
        || !path.rels.is_empty()
    {
        return None;
    }
    path.nodes[0].variable.clone()
}

/// Collect all entity variables (nodes and relationships) bound by `patterns`
/// that are NOT `anchor` — every such variable is non-null whenever the
/// `OPTIONAL MATCH` matches and `NULL` when it misses.
fn fresh_optional_entity_vars(patterns: &[PathPattern], anchor: &SmallName) -> HashSet<SmallName> {
    let mut vars = HashSet::new();
    for path in patterns {
        for node in &path.nodes {
            if let Some(v) = &node.variable {
                if v != anchor {
                    vars.insert(v.clone());
                }
            }
        }
        for rel in &path.rels {
            if let Some(v) = &rel.variable {
                if v != anchor {
                    vars.insert(v.clone());
                }
            }
        }
    }
    vars
}

/// Check whether `expr` is `count(<var>)` (non-distinct) where `<var>` is in
/// `fresh_opt_vars`.
fn is_non_distinct_count_of_fresh(expr: &Expr, fresh_opt_vars: &HashSet<SmallName>) -> bool {
    let Expr::Function {
        name,
        args,
        distinct: false,
    } = expr
    else {
        return false;
    };
    if name.with_str(classify_aggregate) != Some(AggregateKind::Count) {
        return false;
    }
    matches!(args.as_slice(), [Expr::Variable(v)] if fresh_opt_vars.contains(v))
}

/// Inspect an expression inside a `WITH` projection item. Returns `Ok(has_count)`
/// if every aggregate call in `expr` is `count(opt_var)` (and no fresh optional
/// variable is referenced outside `count(opt_var)`), or `Err(())` to decline.
fn check_item_expr(expr: &Expr, fresh_opt_vars: &HashSet<SmallName>) -> Result<bool, ()> {
    if is_non_distinct_count_of_fresh(expr, fresh_opt_vars) {
        return Ok(true);
    }
    if is_agg_call(expr) {
        return Err(());
    }
    match expr {
        Expr::Star => Err(()),
        Expr::Variable(v) => {
            if fresh_opt_vars.contains(v) {
                Err(())
            } else {
                Ok(false)
            }
        }
        scoped if scoped.is_scope_bearing() => {
            let mut vars = HashSet::new();
            expr_vars(scoped, &mut vars);
            if fresh_opt_vars
                .iter()
                .any(|v| v.with_str(|s| vars.contains(s)))
            {
                Err(())
            } else {
                Ok(false)
            }
        }
        mp @ Expr::MapProjection { items, .. } => {
            if map_projection_shorthand_names(items)
                .any(|name| fresh_opt_vars.iter().any(|v| v.with_str(|s| s == name)))
            {
                return Err(());
            }
            let mut found = false;
            let mut bad = false;
            mp.each_child(&mut |child| {
                if bad {
                    return;
                }
                match check_item_expr(child, fresh_opt_vars) {
                    Ok(hit) => found |= hit,
                    Err(()) => bad = true,
                }
            });
            if bad {
                Err(())
            } else {
                Ok(found)
            }
        }
        other => {
            let mut found = false;
            let mut bad = false;
            other.each_child(&mut |child| {
                if bad {
                    return;
                }
                match check_item_expr(child, fresh_opt_vars) {
                    Ok(hit) => found |= hit,
                    Err(()) => bad = true,
                }
            });
            if bad {
                Err(())
            } else {
                Ok(found)
            }
        }
    }
}

/// Replace every `count(opt_var)` in `expr` with `replacement`.
fn replace_count_with_subquery(
    expr: &Expr,
    fresh_opt_vars: &HashSet<SmallName>,
    replacement: &Expr,
) -> Expr {
    if is_non_distinct_count_of_fresh(expr, fresh_opt_vars) {
        return replacement.clone();
    }
    let Ok(mapped) = expr.map_children::<Infallible>(&mut |child| {
        Ok(replace_count_with_subquery(
            child,
            fresh_opt_vars,
            replacement,
        ))
    });
    mapped
}

/// Rewrite leading `MATCH (u:L) OPTIONAL MATCH ... WITH u, count(k) AS ...`
/// into `MATCH (u:L) WITH u, COUNT { MATCH ... } AS ...` when `clauses` is a
/// row-free part (`!facts.entering_rows`).
pub(crate) fn rewrite_optional_match_count_to_subquery(clauses: &mut Vec<Clause>) {
    if clauses.len() < 3 {
        return;
    }
    let Some(anchor) = single_unique_node_match_var(&clauses[0]) else {
        return;
    };

    let Clause::Match {
        optional: true,
        patterns: opt_patterns,
        search: None,
        ..
    } = &clauses[1]
    else {
        return;
    };
    if opt_patterns.is_empty()
        || opt_patterns
            .iter()
            .any(|p| p.has_path_name() || p.selector.is_some() || p.needs_gpm())
    {
        return;
    }
    let fresh_opt_vars = fresh_optional_entity_vars(opt_patterns, &anchor);
    if fresh_opt_vars.is_empty() {
        return;
    }

    let Clause::With {
        group_by: None,
        items,
        order,
        where_clause: with_where,
        ..
    } = &clauses[2]
    else {
        return;
    };

    // Anchor `u` must appear as an explicit grouping key so every input row
    // from `MATCH (u:L)` maps 1-to-1 to a group.
    let anchor_is_key = items
        .iter()
        .any(|p| matches!(&p.expr, Expr::Variable(v) if v == &anchor));
    if !anchor_is_key {
        return;
    }

    // Every projection item must only use `count(opt_var)` as its aggregate
    // and never reference any fresh optional variable outside `count(opt_var)`.
    let mut found_count = false;
    for item in items {
        match check_item_expr(&item.expr, &fresh_opt_vars) {
            Ok(hit) => found_count |= hit,
            Err(()) => return,
        }
    }
    if !found_count {
        return;
    }

    // Ensure `WITH`'s `ORDER BY` and `WHERE` do not contain aggregates or
    // direct references to fresh optional variables (referencing the projected
    // alias like `degree` is fine).
    let mut extra_vars = HashSet::new();
    for o in order {
        if is_agg_expr(&o.expr) {
            return;
        }
        expr_vars(&o.expr, &mut extra_vars);
    }
    if let Some(w) = with_where {
        if is_agg_expr(w) {
            return;
        }
        expr_vars(w, &mut extra_vars);
    }
    if fresh_opt_vars
        .iter()
        .any(|v| v.with_str(|s| extra_vars.contains(s)))
    {
        return;
    }

    // Build `COUNT { MATCH <opt_patterns> [WHERE <opt_where>] }` from the
    // cloned OPTIONAL MATCH clause with `optional = false` so match_mode /
    // planner hints are preserved verbatim.
    let mut inner_match = clauses[1].clone();
    if let Clause::Match { optional, .. } = &mut inner_match {
        *optional = false;
    }
    let count_subquery = Expr::CountSubquery {
        query: Query {
            value_defs: Vec::new(),
            parts: vec![SingleQuery {
                value_defs: Vec::new(),
                clauses: vec![inner_match],
            }],
            union_all: Vec::new(),
            next: None,
            authored_alias_calls: Vec::new(),
        },
        origin: SubqueryOrigin::Subquery,
    };

    if let Clause::With { items, .. } = &mut clauses[2] {
        for item in items.iter_mut() {
            item.expr = replace_count_with_subquery(&item.expr, &fresh_opt_vars, &count_subquery);
        }
    }
    clauses.remove(1);
}
