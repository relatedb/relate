//! Nested-scope recursion (`EXISTS`/`COUNT`/`COLLECT`/`CALL`/`WHEN`) and
//! pass-through `WITH ... WHERE` push-down for post-bind MATCH rewrites
//! (ADR-0024).

use std::collections::HashSet;

use relate_ir::{CallArgs, CallScope, Clause, Expr, MapProjectionItem, Query};
use relate_names::SmallName;

use crate::rewrite::{flatten_into, rewrite_part_with_outer};
use crate::rewrite_exprs::{rewrite_non_projection_clause, rewrite_pattern_exprs, ClauseRewriter};
use crate::stats::PatternStats;

/// Push `WHERE` conjuncts from a pure pass-through `WITH` into the
/// immediately preceding crossing `MATCH` so they can fold into node/rel
/// patterns, trigger index seeks or pattern reversal, and admit kernels.
///
/// Soundness guards (every one required):
/// - `WITH` has no `DISTINCT`, no `GROUP BY`, no `ORDER BY` (avoids
///   suppressing errors in `ORDER BY` expressions), no `SKIP`/`LIMIT`,
///   and every projected item is either `*` or an unrenamed `Expr::Variable`
///   (pure, infallible pass-through — no computed expressions that might
///   error before `WHERE`, no aggregates, no alias-shadowing renames).
/// - The preceding clause is a non-`OPTIONAL`, non-`SEARCH` `MATCH` whose
///   patterns carry no `PathSelector` and no `shortestPath`/`allShortestPaths`
///   function (in Cypher, `WITH ... WHERE` after a shortest-path `MATCH`
///   filters the chosen shortest path rather than constraining inside the
///   search).
/// - Every variable referenced by a pushed conjunct is carried through by
///   the `WITH` (and non-empty, matching `push_match_where_down`).
pub(crate) fn push_passthrough_with_where_down(clauses: &mut [Clause]) {
    for i in 1..clauses.len() {
        let Some((has_wildcard, passthrough)) = passthrough_with_vars(&clauses[i]) else {
            continue;
        };
        if !preceding_match_accepts_with_where(&clauses[i - 1]) {
            continue;
        }
        let Clause::With { where_clause, .. } = &mut clauses[i] else {
            unreachable!("validated by passthrough_with_vars");
        };
        let Some(expr) = where_clause.take() else {
            continue;
        };
        let mut conjuncts = Vec::new();
        flatten_into(expr, &mut conjuncts);
        let mut pushed = Vec::new();
        let mut kept = Vec::new();
        for conjunct in conjuncts {
            let mut vars = HashSet::new();
            relate_ir::expr_vars(&conjunct, &mut vars);
            let eligible =
                !vars.is_empty() && (has_wildcard || vars.iter().all(|v| passthrough.contains(v)));
            if eligible {
                pushed.push(conjunct);
            } else {
                kept.push(conjunct);
            }
        }
        *where_clause = Expr::conjunction(kept);
        if !pushed.is_empty() {
            let Clause::Match {
                where_clause: match_where,
                ..
            } = &mut clauses[i - 1]
            else {
                unreachable!("validated by preceding_match_accepts_with_where");
            };
            let mut combined = Vec::new();
            if let Some(existing) = match_where.take() {
                flatten_into(existing, &mut combined);
            }
            combined.extend(pushed);
            *match_where = Expr::conjunction(combined);
        }
    }
}

fn passthrough_with_vars(clause: &Clause) -> Option<(bool, HashSet<String>)> {
    let Clause::With {
        distinct: false,
        group_by: None,
        items,
        order,
        skip: None,
        limit: None,
        where_clause: Some(_),
        ..
    } = clause
    else {
        return None;
    };
    if !order.is_empty() {
        return None;
    }
    let mut has_wildcard = false;
    let mut names = HashSet::new();
    for item in items {
        match &item.expr {
            Expr::Star => {
                has_wildcard = true;
            }
            Expr::Variable(var) => {
                if let Some(alias) = &item.alias {
                    if alias != var {
                        return None;
                    }
                }
                names.insert(var.to_string());
            }
            _ => return None,
        }
    }
    Some((has_wildcard, names))
}

fn preceding_match_accepts_with_where(clause: &Clause) -> bool {
    let Clause::Match {
        optional: false,
        search: None,
        patterns,
        ..
    } = clause
    else {
        return false;
    };
    !patterns
        .iter()
        .any(|p| p.selector.is_some() || p.is_shortest_path_function)
}

/// Rewrite every `SingleQuery` part and `NEXT` stage of `query`, seeding each
/// part of the initial stage with `(outer_scope, outer_bound)`.
pub(crate) fn rewrite_query_with_outer(
    query: &mut Query,
    outer_scope: &[String],
    outer_bound: &HashSet<String>,
    stats: &dyn PatternStats,
) {
    for part in &mut query.parts {
        rewrite_part_with_outer(&mut part.clauses, outer_scope, outer_bound, stats);
    }
    if let Some(next) = query.next.as_deref_mut() {
        rewrite_query_with_outer(next, &[], &HashSet::new(), stats);
    }
}

struct SubqueryRewriter<'a> {
    scope: &'a [String],
    bound: &'a HashSet<String>,
    stats: &'a dyn PatternStats,
}

impl ClauseRewriter for SubqueryRewriter<'_> {
    fn name_conflicts(&self, _name: &SmallName) -> bool {
        false
    }

    fn rewrite_expr(&mut self, expr: &mut Expr) -> bool {
        rewrite_expr_subqueries(expr, self.scope, self.bound, self.stats);
        true
    }
}

/// Rewrite nested subquery bodies (`CALL { ... }`, `WHEN/THEN/ELSE`, and
/// `EXISTS`/`COUNT`/`COLLECT` subquery expressions) inside `clause`.
///
/// `pre_scope`/`pre_bound` is the scope visible *before* `clause` projects
/// (needed for `WITH` item expressions, `CALL` scope imports, `UNWIND`, etc.);
/// `post_scope`/`post_bound` is the scope visible *after* `clause` binds
/// (needed for `MATCH ... WHERE`, `WITH ... WHERE`, `RETURN`, etc.).
pub(crate) fn rewrite_clause_subqueries(
    clause: &mut Clause,
    pre_scope: &[String],
    pre_bound: &HashSet<String>,
    post_scope: &[String],
    post_bound: &HashSet<String>,
    stats: &dyn PatternStats,
) {
    match clause {
        Clause::Match {
            patterns,
            where_clause,
            ..
        } => {
            for p in patterns {
                rewrite_pattern_exprs(p, &mut |e| {
                    rewrite_expr_subqueries(e, post_scope, post_bound, stats);
                    true
                });
            }
            if let Some(w) = where_clause {
                rewrite_expr_subqueries(w, post_scope, post_bound, stats);
            }
        }
        Clause::With {
            items,
            order,
            skip,
            limit,
            where_clause,
            group_by,
            ..
        } => {
            for item in items {
                rewrite_expr_subqueries(&mut item.expr, pre_scope, pre_bound, stats);
            }
            if let Some(keys) = group_by {
                for key in keys {
                    rewrite_expr_subqueries(key, pre_scope, pre_bound, stats);
                }
            }
            for o in order {
                rewrite_expr_subqueries(&mut o.expr, post_scope, post_bound, stats);
            }
            if let Some(s) = skip {
                rewrite_expr_subqueries(s, post_scope, post_bound, stats);
            }
            if let Some(l) = limit {
                rewrite_expr_subqueries(l, post_scope, post_bound, stats);
            }
            if let Some(w) = where_clause {
                rewrite_expr_subqueries(w, post_scope, post_bound, stats);
            }
        }
        Clause::Return {
            items,
            order,
            skip,
            limit,
            group_by,
            ..
        } => {
            for item in items {
                rewrite_expr_subqueries(&mut item.expr, post_scope, post_bound, stats);
            }
            if let Some(keys) = group_by {
                for key in keys {
                    rewrite_expr_subqueries(key, post_scope, post_bound, stats);
                }
            }
            for o in order {
                rewrite_expr_subqueries(&mut o.expr, post_scope, post_bound, stats);
            }
            if let Some(s) = skip {
                rewrite_expr_subqueries(s, post_scope, post_bound, stats);
            }
            if let Some(l) = limit {
                rewrite_expr_subqueries(l, post_scope, post_bound, stats);
            }
        }
        Clause::CallSubquery { query, scope, .. } => match scope {
            CallScope::None => rewrite_query_with_outer(query, &[], &HashSet::new(), stats),
            CallScope::Wildcard => rewrite_query_with_outer(query, pre_scope, pre_bound, stats),
            CallScope::Vars(vars) => {
                let imported_scope: Vec<String> = vars.iter().map(|v| v.to_string()).collect();
                let imported_bound: HashSet<String> = imported_scope.iter().cloned().collect();
                rewrite_query_with_outer(query, &imported_scope, &imported_bound, stats);
            }
        },
        Clause::Conditional {
            branches,
            else_query,
        } => {
            for (cond, branch) in branches {
                rewrite_expr_subqueries(cond, pre_scope, pre_bound, stats);
                rewrite_query_with_outer(branch, pre_scope, pre_bound, stats);
            }
            if let Some(else_q) = else_query.as_deref_mut() {
                rewrite_query_with_outer(else_q, pre_scope, pre_bound, stats);
            }
        }
        Clause::Foreach {
            variable,
            list,
            clauses,
        } => {
            rewrite_expr_subqueries(list, pre_scope, pre_bound, stats);
            let mut body_scope = post_scope.to_vec();
            let mut body_bound = post_bound.clone();
            let v = variable.to_string();
            if body_bound.insert(v.clone()) {
                body_scope.push(v);
            }
            for inner in clauses {
                rewrite_clause_subqueries(
                    inner,
                    &body_scope,
                    &body_bound,
                    &body_scope,
                    &body_bound,
                    stats,
                );
            }
        }
        Clause::Call {
            args, where_clause, ..
        } => {
            if let CallArgs::Explicit(exprs) = args {
                for e in exprs {
                    rewrite_expr_subqueries(e, pre_scope, pre_bound, stats);
                }
            }
            if let Some(w) = where_clause {
                rewrite_expr_subqueries(w, post_scope, post_bound, stats);
            }
        }
        Clause::Create { .. }
        | Clause::Merge { .. }
        | Clause::Delete { .. }
        | Clause::Set { .. }
        | Clause::Remove { .. }
        | Clause::Unwind { .. }
        | Clause::LoadCsv { .. } => {
            let (scope, bound) = match clause {
                Clause::Unwind { .. } | Clause::LoadCsv { .. } | Clause::Create { .. } => {
                    (pre_scope, pre_bound)
                }
                _ => (post_scope, post_bound),
            };
            let mut rewriter = SubqueryRewriter {
                scope,
                bound,
                stats,
            };
            rewrite_non_projection_clause(clause, &mut rewriter);
        }
        Clause::Finish
        | Clause::Catalog(_)
        | Clause::CreateIndex { .. }
        | Clause::DropIndex { .. }
        | Clause::ShowIndexes
        | Clause::Use { .. } => {}
    }
}

fn extend_scope(
    scope: &[String],
    bound: &HashSet<String>,
    names: &[&SmallName],
) -> (Vec<String>, HashSet<String>) {
    let mut inner_scope = scope.to_vec();
    let mut inner_bound = bound.clone();
    for name in names {
        let s = name.to_string();
        if inner_bound.insert(s.clone()) {
            inner_scope.push(s);
        }
    }
    (inner_scope, inner_bound)
}

fn rewrite_expr_subqueries(
    expr: &mut Expr,
    scope: &[String],
    bound: &HashSet<String>,
    stats: &dyn PatternStats,
) {
    match expr {
        Expr::ExistsSubquery { query } | Expr::CountSubquery { query } => {
            rewrite_query_with_outer(query, scope, bound, stats);
        }
        Expr::CollectSubquery { query, path_shadow } => {
            if let Some(shadow) = path_shadow {
                let s_str = shadow.to_string();
                let filtered_scope: Vec<String> = scope
                    .iter()
                    .filter(|n| n.as_str() != s_str.as_str())
                    .cloned()
                    .collect();
                let filtered_bound: HashSet<String> = filtered_scope.iter().cloned().collect();
                rewrite_query_with_outer(query, &filtered_scope, &filtered_bound, stats);
            } else {
                rewrite_query_with_outer(query, scope, bound, stats);
            }
        }
        Expr::RuntimeValue(_)
        | Expr::Null
        | Expr::Bool(_)
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::String(_)
        | Expr::Parameter(_)
        | Expr::Variable(_)
        | Expr::Star
        | Expr::CountStar
        | Expr::DistanceMetric(_) => {}
        Expr::Property { expr, .. }
        | Expr::LabelPredicate { expr, .. }
        | Expr::Unary { expr, .. }
        | Expr::IsType { expr, .. }
        | Expr::IsNormalized { expr, .. } => {
            rewrite_expr_subqueries(expr, scope, bound, stats);
        }
        Expr::DynamicProperty { expr, key } => {
            rewrite_expr_subqueries(expr, scope, bound, stats);
            rewrite_expr_subqueries(key, scope, bound, stats);
        }
        Expr::Binary { left, right, .. } | Expr::ChronoCompare { left, right, .. } => {
            rewrite_expr_subqueries(left, scope, bound, stats);
            rewrite_expr_subqueries(right, scope, bound, stats);
        }
        Expr::Map(entries) => {
            for (_, v) in entries {
                rewrite_expr_subqueries(v, scope, bound, stats);
            }
        }
        Expr::List(items) | Expr::PathConstruct { elements: items } => {
            for item in items {
                rewrite_expr_subqueries(item, scope, bound, stats);
            }
        }
        Expr::Function { args, .. } => {
            for arg in args {
                rewrite_expr_subqueries(arg, scope, bound, stats);
            }
        }
        Expr::Case {
            when_then,
            else_expr,
        } => {
            for (cond, then_e) in when_then {
                rewrite_expr_subqueries(cond, scope, bound, stats);
                rewrite_expr_subqueries(then_e, scope, bound, stats);
            }
            if let Some(e) = else_expr {
                rewrite_expr_subqueries(e, scope, bound, stats);
            }
        }
        Expr::Subscript { expr, index } => {
            rewrite_expr_subqueries(expr, scope, bound, stats);
            rewrite_expr_subqueries(index, scope, bound, stats);
        }
        Expr::Slice { expr, start, end } => {
            rewrite_expr_subqueries(expr, scope, bound, stats);
            if let Some(s) = start {
                rewrite_expr_subqueries(s, scope, bound, stats);
            }
            if let Some(e) = end {
                rewrite_expr_subqueries(e, scope, bound, stats);
            }
        }
        Expr::ListComp {
            ident,
            list,
            predicate,
            projection,
        } => {
            rewrite_expr_subqueries(list, scope, bound, stats);
            let (inner_scope, inner_bound) = extend_scope(scope, bound, &[ident]);
            if let Some(p) = predicate {
                rewrite_expr_subqueries(p, &inner_scope, &inner_bound, stats);
            }
            rewrite_expr_subqueries(projection, &inner_scope, &inner_bound, stats);
        }
        Expr::MapComp {
            key_ident,
            value_ident,
            source,
            predicate,
            key_expr,
            value_expr,
        } => {
            rewrite_expr_subqueries(source, scope, bound, stats);
            let mut names: Vec<&SmallName> = vec![value_ident];
            if let Some(k) = key_ident {
                names.push(k);
            }
            let (inner_scope, inner_bound) = extend_scope(scope, bound, &names);
            if let Some(p) = predicate {
                rewrite_expr_subqueries(p, &inner_scope, &inner_bound, stats);
            }
            rewrite_expr_subqueries(key_expr, &inner_scope, &inner_bound, stats);
            rewrite_expr_subqueries(value_expr, &inner_scope, &inner_bound, stats);
        }
        Expr::Quantifier {
            ident,
            list,
            predicate,
            ..
        } => {
            rewrite_expr_subqueries(list, scope, bound, stats);
            let (inner_scope, inner_bound) = extend_scope(scope, bound, &[ident]);
            rewrite_expr_subqueries(predicate, &inner_scope, &inner_bound, stats);
        }
        Expr::Reduce {
            accumulator,
            initial,
            ident,
            list,
            expression,
        } => {
            rewrite_expr_subqueries(initial, scope, bound, stats);
            rewrite_expr_subqueries(list, scope, bound, stats);
            let (inner_scope, inner_bound) = extend_scope(scope, bound, &[accumulator, ident]);
            rewrite_expr_subqueries(expression, &inner_scope, &inner_bound, stats);
        }
        Expr::AllReduce {
            accumulator,
            initial,
            ident,
            list,
            expression,
            predicate,
        } => {
            rewrite_expr_subqueries(initial, scope, bound, stats);
            rewrite_expr_subqueries(list, scope, bound, stats);
            let (inner_scope, inner_bound) = extend_scope(scope, bound, &[accumulator, ident]);
            rewrite_expr_subqueries(expression, &inner_scope, &inner_bound, stats);
            rewrite_expr_subqueries(predicate, &inner_scope, &inner_bound, stats);
        }
        Expr::MapProjection { expr, items } => {
            rewrite_expr_subqueries(expr, scope, bound, stats);
            for item in items {
                if let MapProjectionItem::KeyValue { value, .. } = item {
                    rewrite_expr_subqueries(value, scope, bound, stats);
                }
            }
        }
        Expr::PatternPred { path } | Expr::ShortestPath { path, .. } => {
            rewrite_pattern_exprs(path, &mut |e| {
                rewrite_expr_subqueries(e, scope, bound, stats);
                true
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use relate_ir::{Clause, Expr};

    fn plan_clauses(cypher: &str) -> Vec<Clause> {
        let ir = relate_front::parse_and_lower(cypher).expect("parse_and_lower");
        let plan = crate::plan(ir, &mut |_| false).expect("plan");
        plan.parts.into_iter().next().unwrap()
    }

    #[test]
    fn pushes_passthrough_with_where_into_preceding_match_and_folds() {
        let clauses = plan_clauses(
            "MATCH (a:Person)-[:KNOWS]->(b:Person) WITH a, b WHERE b.name = 'Alice' RETURN a",
        );
        let Clause::Match {
            patterns,
            where_clause: match_where,
            ..
        } = &clauses[0]
        else {
            panic!("expected MATCH");
        };
        let b_node = patterns[0]
            .nodes
            .iter()
            .find(|n| n.variable.as_ref().is_some_and(|v| v == "b"))
            .expect("node b");
        assert!(
            b_node.properties.is_some(),
            "expected b.name = 'Alice' pushed across WITH and folded into node b"
        );
        assert!(match_where.is_none());
        let Clause::With { where_clause, .. } = &clauses[1] else {
            panic!("expected WITH");
        };
        assert!(where_clause.is_none());
    }

    #[test]
    fn pushes_wildcard_with_where_into_preceding_match() {
        let clauses = plan_clauses(
            "MATCH (a:Person)-[:KNOWS]->(b:Person) WITH * WHERE b.name = 'Alice' RETURN a",
        );
        let Clause::With { where_clause, .. } = &clauses[1] else {
            panic!("expected WITH");
        };
        assert!(where_clause.is_none());
    }

    #[test]
    fn does_not_push_across_distinct_or_computed_or_shortest_path_with() {
        for cypher in [
            "MATCH (a:Person)-[:KNOWS]->(b:Person) WITH DISTINCT a, b WHERE b.name = 'Alice' RETURN a",
            "MATCH (a:Person)-[:KNOWS]->(b:Person) WITH a, b, 1/0 AS boom WHERE b.name = 'Alice' RETURN a",
            "MATCH p = shortestPath((a:Person)-[:KNOWS*..3]->(b:Person)) WITH a, b, p WHERE b.name = 'Alice' RETURN p",
        ] {
            let clauses = plan_clauses(cypher);
            let Clause::With { where_clause, .. } = &clauses[1] else {
                panic!("expected WITH in {cypher}");
            };
            assert!(
                where_clause.is_some(),
                "WITH WHERE must NOT be pushed in: {cypher}"
            );
        }
    }

    #[test]
    fn rewrites_nested_exists_count_collect_and_scoped_call_subqueries() {
        // EXISTS subquery: b.name = 'Alice' folds into inner node b while `a` stays outer-bound.
        let clauses = plan_clauses(
            "MATCH (a:Person) WHERE EXISTS { MATCH (a)-[:KNOWS]->(b:Person) WHERE b.name = 'Alice' } RETURN a",
        );
        let Clause::Match {
            where_clause: Some(Expr::ExistsSubquery { query }),
            ..
        } = &clauses[0]
        else {
            panic!("expected EXISTS subquery in WHERE");
        };
        let Clause::Match {
            patterns,
            where_clause,
            ..
        } = &query.parts[0].clauses[0]
        else {
            panic!("expected inner MATCH");
        };
        let b_node = patterns[0]
            .nodes
            .iter()
            .find(|n| n.variable.as_ref().is_some_and(|v| v == "b"))
            .expect("inner node b");
        assert!(
            b_node.properties.is_some(),
            "EXISTS inner WHERE should fold into b"
        );
        assert!(where_clause.is_none());

        // COUNT subquery in RETURN.
        let clauses = plan_clauses(
            "MATCH (a:Person) RETURN COUNT { MATCH (a)-[:KNOWS]->(b:Person) WHERE b.name = 'Alice' }",
        );
        let Clause::Return { items, .. } = &clauses[1] else {
            panic!("expected RETURN");
        };
        let Expr::CountSubquery { query } = &items[0].expr else {
            panic!("expected COUNT subquery");
        };
        let Clause::Match {
            patterns,
            where_clause,
            ..
        } = &query.parts[0].clauses[0]
        else {
            panic!("expected inner MATCH");
        };
        let b_node = patterns[0]
            .nodes
            .iter()
            .find(|n| n.variable.as_ref().is_some_and(|v| v == "b"))
            .expect("inner node b");
        assert!(
            b_node.properties.is_some(),
            "COUNT inner WHERE should fold into b"
        );
        assert!(where_clause.is_none());

        // Scoped CALL (a) { ... }.
        let clauses = plan_clauses(
            "MATCH (a:Person) CALL (a) { MATCH (a)-[:KNOWS]->(b:Person) WHERE b.name = 'Alice' RETURN b } RETURN b",
        );
        let Clause::CallSubquery { query, .. } = &clauses[1] else {
            panic!("expected CALL subquery");
        };
        let Clause::Match {
            patterns,
            where_clause,
            ..
        } = &query.parts[0].clauses[0]
        else {
            panic!("expected inner MATCH");
        };
        let b_node = patterns[0]
            .nodes
            .iter()
            .find(|n| n.variable.as_ref().is_some_and(|v| v == "b"))
            .expect("inner node b");
        assert!(
            b_node.properties.is_some(),
            "CALL(a) inner WHERE should fold into b"
        );
        assert!(where_clause.is_none());
    }
}
