//! Leading constant-`WITH` propagation and elision.
//!
//! When a top-level entering-row-free query part opens with a plain
//! `WITH <const> AS <var>, …` (no `DISTINCT`, `GROUP BY`, `WHERE`, `ORDER BY`,
//! `SKIP`, or `LIMIT`), every bound variable has a single row-invariant value.
//! Substituting those constants into the downstream clauses and eliding the
//! leading `WITH` exposes concrete literals and parameters to `PatternStats`,
//! `hoist_match_inline_where`, `fold_where`, `order_patterns`, and
//! `plan_match_strategies` (unlocking `WcojIntersect` and `MorselPipeline`).
//!
//! Runs after bind/validation (`validate_query_with_env`) and only on the
//! first stage's top-level `query.parts` — never on `NEXT` stages, `CALL`
//! subqueries, `WHEN`/`ELSE` branches, or `EXISTS`/`COUNT`/`COLLECT`
//! subqueries.

use std::collections::{BTreeSet, HashMap, HashSet};

use relate_ir::{
    Clause, Expr, LabelExpr, MapProjectionItem, NodePattern, PathPattern, PatternElement,
    QuantifiedPathPattern, Query, RelPattern, RemoveItem, SetItem, UnaryOp, WithOrigin,
};
use relate_names::SmallName;

/// Maximum AST node count of a single constant expression in a leading `WITH`.
pub(crate) const MAX_CONST_EXPR_NODES: usize = 64;

/// Maximum cumulative AST nodes substituted across one query part.
pub(crate) const MAX_TOTAL_SUBST_NODES: usize = 1024;

#[derive(Clone)]
struct ConstBinding {
    expr: Expr,
    nodes: usize,
}

#[derive(Default)]
struct SubstState {
    substituted: HashSet<SmallName>,
    total_nodes: usize,
}

impl SubstState {
    fn record(&mut self, name: &SmallName, binding: &ConstBinding) -> Option<Expr> {
        self.total_nodes = self.total_nodes.saturating_add(binding.nodes);
        if self.total_nodes > MAX_TOTAL_SUBST_NODES {
            return None;
        }
        self.substituted.insert(name.clone());
        Some(binding.expr.clone())
    }
}

/// Propagate and elide a leading constant `WITH` clause on one top-level
/// entering-row-free clause list. Leaves `clauses` untouched whenever any
/// eligibility or preservation guard declines.
pub(crate) fn propagate_and_elide_leading_const_with(clauses: &mut Vec<Clause>) {
    if clauses.len() < 2 {
        return;
    }
    let Some((mut active, param_bindings)) = extract_leading_const_with(&clauses[0]) else {
        return;
    };

    let mut rewritten = clauses[1..].to_vec();
    let mut state = SubstState::default();

    for clause in &mut rewritten {
        if active.is_empty() {
            break;
        }
        if !rewrite_clause(clause, &mut active, &mut state) {
            return;
        }
    }

    // Preserve `plan_parameter_names` / `plan_missing_parameters`: if any
    // leading binding carried a `$param` that was never substituted downstream,
    // eliding the `WITH` would silently drop that parameter from the plan.
    if param_bindings
        .iter()
        .any(|name| !state.substituted.contains(name))
    {
        return;
    }

    *clauses = rewritten;
}

/// Extract `(bindings, param_bindings)` if `clause` is an eligible leading
/// constant `WITH`.
fn extract_leading_const_with(
    clause: &Clause,
) -> Option<(HashMap<SmallName, ConstBinding>, HashSet<SmallName>)> {
    let Clause::With {
        distinct: false,
        group_by: None,
        items,
        order,
        skip: None,
        limit: None,
        where_clause: None,
        origin: WithOrigin::Explicit,
    } = clause
    else {
        return None;
    };
    if items.is_empty() || !order.is_empty() {
        return None;
    }

    let mut bindings = HashMap::with_capacity(items.len());
    let mut param_bindings = HashSet::new();
    for item in items {
        let alias = item.alias.as_ref()?;
        let nodes = const_expr_size(&item.expr)?;
        if item
            .expr
            .any(&mut |expr| matches!(expr, Expr::Parameter(_)))
        {
            param_bindings.insert(alias.clone());
        }
        let binding = ConstBinding {
            expr: item.expr.clone(),
            nodes,
        };
        if bindings.insert(alias.clone(), binding).is_some() {
            return None;
        }
    }
    Some((bindings, param_bindings))
}

/// AST node count of a pure row-invariant constant, or `None` if `expr` is
/// not a pure constant or exceeds [`MAX_CONST_EXPR_NODES`].
///
/// Pure constants are [`Expr::is_seek_const`] literals/parameters, signed
/// numeric literals (`+1`, `-1`, `-3.5`), and list/map literals recursively
/// composed solely of pure constants.
fn const_expr_size(expr: &Expr) -> Option<usize> {
    let size = if expr.is_seek_const() {
        1
    } else {
        match expr {
            Expr::Unary {
                op: UnaryOp::Plus | UnaryOp::Minus,
                expr: inner,
            } if matches!(inner.as_ref(), Expr::Int(_) | Expr::Float(_)) => 2,
            Expr::List(items) => {
                let mut total = 1usize;
                for item in items {
                    total = total.checked_add(const_expr_size(item)?)?;
                    if total > MAX_CONST_EXPR_NODES {
                        return None;
                    }
                }
                total
            }
            Expr::Map(entries) => {
                let mut total = 1usize;
                for (_, value) in entries {
                    total = total.checked_add(const_expr_size(value)?)?;
                    if total > MAX_CONST_EXPR_NODES {
                        return None;
                    }
                }
                total
            }
            _ => return None,
        }
    };
    (size <= MAX_CONST_EXPR_NODES).then_some(size)
}

/// Substitute `active` constants into one downstream clause. Returns `false`
/// to decline the whole rewrite without mutating the original clause list.
fn rewrite_clause(
    clause: &mut Clause,
    active: &mut HashMap<SmallName, ConstBinding>,
    state: &mut SubstState,
) -> bool {
    match clause {
        Clause::Match {
            patterns,
            where_clause,
            search,
            ..
        } => {
            if search.is_some()
                || patterns
                    .iter()
                    .any(|pattern| pattern_binds_any(pattern, active))
            {
                return false;
            }
            patterns
                .iter_mut()
                .all(|pattern| subst_pattern(pattern, active, state))
                && subst_opt_expr(where_clause, active, state)
        }
        Clause::Create { patterns } => {
            if patterns
                .iter()
                .any(|pattern| pattern_binds_any(pattern, active))
            {
                return false;
            }
            patterns
                .iter_mut()
                .all(|pattern| subst_pattern(pattern, active, state))
        }
        Clause::Merge {
            pattern,
            on_create,
            on_match,
        } => {
            !pattern_binds_any(pattern, active)
                && subst_pattern(pattern, active, state)
                && on_create
                    .iter_mut()
                    .all(|item| subst_set_item(item, active, state))
                && on_match
                    .iter_mut()
                    .all(|item| subst_set_item(item, active, state))
        }
        Clause::Delete { expressions, .. } => subst_expr_slice(expressions, active, state),
        Clause::Set { items } => items
            .iter_mut()
            .all(|item| subst_set_item(item, active, state)),
        Clause::Remove { items } => items
            .iter_mut()
            .all(|item| subst_remove_item(item, active, state)),
        Clause::Unwind { expression, alias } => {
            !active.contains_key(alias) && subst_expr_in_place(expression, active, state)
        }
        Clause::LoadCsv { url, variable, .. } => {
            !active.contains_key(variable) && subst_expr_in_place(url, active, state)
        }
        Clause::With {
            group_by,
            items,
            order,
            skip,
            limit,
            where_clause,
            ..
        } => {
            // Wildcard carries the elided names forward; unaliased items or
            // post-projection ORDER BY / WHERE / SKIP / LIMIT referencing an
            // active variable decline cleanly.
            if items.iter().any(|item| matches!(item.expr, Expr::Star))
                || items
                    .iter()
                    .any(|item| item.alias.is_none() && expr_mentions_active(&item.expr, active))
                || order
                    .iter()
                    .any(|item| expr_mentions_active(&item.expr, active))
                || skip
                    .as_ref()
                    .is_some_and(|expr| expr_mentions_active(expr, active))
                || limit
                    .as_ref()
                    .is_some_and(|expr| expr_mentions_active(expr, active))
                || where_clause
                    .as_ref()
                    .is_some_and(|expr| expr_mentions_active(expr, active))
            {
                return false;
            }
            if !items
                .iter_mut()
                .all(|item| subst_expr_in_place(&mut item.expr, active, state))
            {
                return false;
            }
            if let Some(keys) = group_by {
                if !subst_expr_slice(keys, active, state) {
                    return false;
                }
            }
            // A non-wildcard WITH replaces the entire scope: every leading
            // constant is now either dropped or re-bound by this WITH.
            active.clear();
            true
        }
        Clause::Return {
            group_by,
            items,
            order,
            skip,
            limit,
            ..
        } => {
            // Wildcard would expose the elided columns; unaliased items
            // referencing an active variable would change their output column
            // name if substituted.
            if items.iter().any(|item| matches!(item.expr, Expr::Star))
                || items
                    .iter()
                    .any(|item| item.alias.is_none() && expr_mentions_active(&item.expr, active))
            {
                return false;
            }
            let return_names: HashSet<String> = items
                .iter()
                .enumerate()
                .map(|(index, item)| item.output_name(index))
                .collect();
            if !items
                .iter_mut()
                .all(|item| subst_expr_in_place(&mut item.expr, active, state))
            {
                return false;
            }
            if let Some(keys) = group_by {
                if !subst_expr_slice(keys, active, state) {
                    return false;
                }
            }
            if !subst_opt_expr(skip, active, state) || !subst_opt_expr(limit, active, state) {
                return false;
            }
            if !order.is_empty() {
                // `RETURN a.x AS r ORDER BY r` resolves `r` to the projected
                // alias, not the leading WITH binding.
                let order_active: HashMap<SmallName, ConstBinding> = active
                    .iter()
                    .filter(|(name, _)| !name.with_str(|text| return_names.contains(text)))
                    .map(|(name, binding)| (name.clone(), binding.clone()))
                    .collect();
                if !order
                    .iter_mut()
                    .all(|item| subst_expr_in_place(&mut item.expr, &order_active, state))
                {
                    return false;
                }
            }
            active.clear();
            true
        }
        Clause::Finish => true,
        Clause::Call { .. }
        | Clause::CallSubquery { .. }
        | Clause::Foreach { .. }
        | Clause::Conditional { .. }
        | Clause::Catalog(_)
        | Clause::CreateIndex { .. }
        | Clause::DropIndex { .. }
        | Clause::ShowIndexes
        | Clause::Use { .. } => false,
    }
}

fn subst_expr_in_place(
    expr: &mut Expr,
    active: &HashMap<SmallName, ConstBinding>,
    state: &mut SubstState,
) -> bool {
    let Some(next) = subst_expr(expr, active, state) else {
        return false;
    };
    *expr = next;
    true
}

fn subst_opt_expr(
    expr: &mut Option<Expr>,
    active: &HashMap<SmallName, ConstBinding>,
    state: &mut SubstState,
) -> bool {
    match expr {
        None => true,
        Some(inner) => subst_expr_in_place(inner, active, state),
    }
}

fn subst_expr_slice(
    exprs: &mut [Expr],
    active: &HashMap<SmallName, ConstBinding>,
    state: &mut SubstState,
) -> bool {
    exprs
        .iter_mut()
        .all(|expr| subst_expr_in_place(expr, active, state))
}

/// Guard a `SET`/`REMOVE` target: decline if rooted in an active constant
/// (preserving runtime vs compile-time target errors), then substitute any
/// nested expressions (e.g. `SET (nodes[i]):L` or `SET n[k] = v`).
fn subst_write_target(
    target: &mut Expr,
    active: &HashMap<SmallName, ConstBinding>,
    state: &mut SubstState,
) -> bool {
    !relate_ir::root_variable(target).is_some_and(|var| active.contains_key(var))
        && subst_expr_in_place(target, active, state)
}

fn subst_set_item(
    item: &mut SetItem,
    active: &HashMap<SmallName, ConstBinding>,
    state: &mut SubstState,
) -> bool {
    match item {
        SetItem::Property { target, value }
        | SetItem::ReplaceAll { target, value }
        | SetItem::MergeMap { target, value }
        | SetItem::LabelsFunction { target, value, .. } => {
            subst_write_target(target, active, state) && subst_expr_in_place(value, active, state)
        }
        SetItem::Labels { target, labels } => {
            subst_write_target(target, active, state)
                && labels
                    .iter_mut()
                    .all(|label| subst_label_expr(label, active, state))
        }
    }
}

fn subst_remove_item(
    item: &mut RemoveItem,
    active: &HashMap<SmallName, ConstBinding>,
    state: &mut SubstState,
) -> bool {
    match item {
        RemoveItem::Property { target } => subst_write_target(target, active, state),
        RemoveItem::Labels { target, labels } => {
            subst_write_target(target, active, state)
                && labels
                    .iter_mut()
                    .all(|label| subst_label_expr(label, active, state))
        }
    }
}

/// Whether `pattern` declares any node, relationship, path, or subpath
/// variable matching a name in `active` (checking both compact and GPM views).
fn pattern_binds_any(pattern: &PathPattern, active: &HashMap<SmallName, ConstBinding>) -> bool {
    if pattern.path_names().any(|name| active.contains_key(name))
        || relate_ir::path_pattern_vars(pattern).any(|name| active.contains_key(name))
    {
        return true;
    }
    let mut hit = false;
    for element in &pattern.elements {
        relate_ir::each_element_binding_name(element, &mut |name| {
            hit |= active.contains_key(name);
        });
        if hit {
            return true;
        }
    }
    false
}

fn subst_path_clone(
    path: &PathPattern,
    active: &HashMap<SmallName, ConstBinding>,
    state: &mut SubstState,
) -> Option<PathPattern> {
    if pattern_binds_any(path, active) {
        return None;
    }
    let mut cloned = path.clone();
    subst_pattern(&mut cloned, active, state).then_some(cloned)
}

fn subst_pattern(
    pattern: &mut PathPattern,
    active: &HashMap<SmallName, ConstBinding>,
    state: &mut SubstState,
) -> bool {
    pattern
        .nodes
        .iter_mut()
        .all(|node| subst_node_pattern(node, active, state))
        && pattern
            .rels
            .iter_mut()
            .all(|rel| subst_rel_pattern(rel, active, state))
        && subst_elements(&mut pattern.elements, active, state)
        && pattern
            .where_clause
            .as_deref_mut()
            .is_none_or(|expr| subst_expr_in_place(expr, active, state))
}

fn subst_elements(
    elements: &mut [PatternElement],
    active: &HashMap<SmallName, ConstBinding>,
    state: &mut SubstState,
) -> bool {
    elements.iter_mut().all(|element| match element {
        PatternElement::Node(node) => subst_node_pattern(node, active, state),
        PatternElement::Relationship(rel) => subst_rel_pattern(rel, active, state),
        PatternElement::Quantified(qpp) => subst_qpp(qpp, active, state),
    })
}

fn subst_qpp(
    qpp: &mut QuantifiedPathPattern,
    active: &HashMap<SmallName, ConstBinding>,
    state: &mut SubstState,
) -> bool {
    subst_elements(&mut qpp.elements, active, state)
        && subst_opt_expr(&mut qpp.where_clause, active, state)
}

fn subst_node_pattern(
    node: &mut NodePattern,
    active: &HashMap<SmallName, ConstBinding>,
    state: &mut SubstState,
) -> bool {
    node.label_expr
        .as_mut()
        .is_none_or(|label_expr| subst_label_expr(label_expr, active, state))
        && subst_opt_expr(&mut node.properties, active, state)
        && subst_opt_expr(&mut node.where_clause, active, state)
}

fn subst_rel_pattern(
    rel: &mut RelPattern,
    active: &HashMap<SmallName, ConstBinding>,
    state: &mut SubstState,
) -> bool {
    rel.type_expr
        .as_mut()
        .is_none_or(|type_expr| subst_label_expr(type_expr, active, state))
        && subst_opt_expr(&mut rel.properties, active, state)
        && subst_opt_expr(&mut rel.where_clause, active, state)
}

fn subst_label_expr(
    label_expr: &mut LabelExpr,
    active: &HashMap<SmallName, ConstBinding>,
    state: &mut SubstState,
) -> bool {
    match label_expr {
        LabelExpr::Dynamic { expr, .. } => subst_expr_in_place(expr, active, state),
        LabelExpr::Not(inner) => subst_label_expr(inner, active, state),
        LabelExpr::And(items) | LabelExpr::Or(items) => items
            .iter_mut()
            .all(|item| subst_label_expr(item, active, state)),
        LabelExpr::Label(_) | LabelExpr::Wildcard => true,
    }
}

/// Scope-respecting expression substitution. Reuses [`Expr::map_children`] for
/// all non-binding, non-scope-bearing variants so new expression variants stay
/// covered automatically.
fn subst_expr(
    expr: &Expr,
    active: &HashMap<SmallName, ConstBinding>,
    state: &mut SubstState,
) -> Option<Expr> {
    if active.is_empty() {
        return Some(expr.clone());
    }
    match expr {
        Expr::Variable(name) => match active.get(name) {
            Some(binding) => state.record(name, binding),
            None => Some(expr.clone()),
        },
        Expr::MapProjection { expr, items } => {
            let expr = Box::new(subst_expr(expr, active, state)?);
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    MapProjectionItem::KeyValue { key, value } => {
                        out.push(MapProjectionItem::KeyValue {
                            key: key.clone(),
                            value: subst_expr(value, active, state)?,
                        });
                    }
                    MapProjectionItem::Variable { name } => match active.get(name) {
                        Some(binding) => out.push(MapProjectionItem::KeyValue {
                            key: name.clone(),
                            value: state.record(name, binding)?,
                        }),
                        None => out.push(MapProjectionItem::Variable { name: name.clone() }),
                    },
                    MapProjectionItem::Property { .. } | MapProjectionItem::AllProperties => {
                        out.push(item.clone());
                    }
                }
            }
            Some(Expr::MapProjection { expr, items: out })
        }
        Expr::ListComp {
            ident,
            list,
            predicate,
            projection,
        } => {
            let list = Box::new(subst_expr(list, active, state)?);
            let inner = without_bindings(active, [ident]);
            let predicate = subst_opt_boxed_expr(predicate.as_deref(), &inner, state)?;
            let projection = Box::new(subst_expr(projection, &inner, state)?);
            Some(Expr::ListComp {
                ident: ident.clone(),
                list,
                predicate,
                projection,
            })
        }
        Expr::MapComp {
            key_ident,
            value_ident,
            source,
            predicate,
            key_expr,
            value_expr,
        } => {
            let source = Box::new(subst_expr(source, active, state)?);
            let inner =
                without_bindings(active, key_ident.iter().chain(std::iter::once(value_ident)));
            let predicate = subst_opt_boxed_expr(predicate.as_deref(), &inner, state)?;
            let key_expr = Box::new(subst_expr(key_expr, &inner, state)?);
            let value_expr = Box::new(subst_expr(value_expr, &inner, state)?);
            Some(Expr::MapComp {
                key_ident: key_ident.clone(),
                value_ident: value_ident.clone(),
                source,
                predicate,
                key_expr,
                value_expr,
            })
        }
        Expr::Quantifier {
            kind,
            ident,
            list,
            predicate,
        } => {
            let list = Box::new(subst_expr(list, active, state)?);
            let inner = without_bindings(active, [ident]);
            let predicate = Box::new(subst_expr(predicate, &inner, state)?);
            Some(Expr::Quantifier {
                kind: *kind,
                ident: ident.clone(),
                list,
                predicate,
            })
        }
        Expr::Reduce {
            accumulator,
            initial,
            ident,
            list,
            expression,
        } => {
            let initial = Box::new(subst_expr(initial, active, state)?);
            let list = Box::new(subst_expr(list, active, state)?);
            let inner = without_bindings(active, [accumulator, ident]);
            let expression = Box::new(subst_expr(expression, &inner, state)?);
            Some(Expr::Reduce {
                accumulator: accumulator.clone(),
                initial,
                ident: ident.clone(),
                list,
                expression,
            })
        }
        Expr::AllReduce {
            accumulator,
            initial,
            ident,
            list,
            expression,
            predicate,
        } => {
            let initial = Box::new(subst_expr(initial, active, state)?);
            let list = Box::new(subst_expr(list, active, state)?);
            let inner = without_bindings(active, [accumulator, ident]);
            let expression = Box::new(subst_expr(expression, &inner, state)?);
            let predicate = Box::new(subst_expr(predicate, &inner, state)?);
            Some(Expr::AllReduce {
                accumulator: accumulator.clone(),
                initial,
                ident: ident.clone(),
                list,
                expression,
                predicate,
            })
        }
        Expr::PatternPred { path } => Some(Expr::PatternPred {
            path: subst_path_clone(path, active, state)?,
        }),
        Expr::ShortestPath { all, path } => Some(Expr::ShortestPath {
            all: *all,
            path: subst_path_clone(path, active, state)?,
        }),
        Expr::ExistsSubquery { query }
        | Expr::CountSubquery { query }
        | Expr::CollectSubquery { query, .. } => {
            if subquery_mentions_active_or_star(query, active) {
                return None;
            }
            Some(expr.clone())
        }
        other => {
            debug_assert!(
                !other.binds_identifiers() && !other.is_scope_bearing(),
                "unhandled binding or scope-bearing variant in const_with::subst_expr: {other:?}"
            );
            other
                .map_children(&mut |child| subst_expr(child, active, state).ok_or(()))
                .ok()
        }
    }
}

fn subst_opt_boxed_expr(
    expr: Option<&Expr>,
    active: &HashMap<SmallName, ConstBinding>,
    state: &mut SubstState,
) -> Option<Option<Box<Expr>>> {
    match expr {
        None => Some(None),
        Some(inner) => subst_expr(inner, active, state).map(|e| Some(Box::new(e))),
    }
}

fn without_bindings<'a>(
    active: &HashMap<SmallName, ConstBinding>,
    bound: impl IntoIterator<Item = &'a SmallName>,
) -> HashMap<SmallName, ConstBinding> {
    let mut inner = active.clone();
    for name in bound {
        inner.remove(name);
    }
    inner
}

fn expr_mentions_active(expr: &Expr, active: &HashMap<SmallName, ConstBinding>) -> bool {
    !relate_ir::all_vars_satisfy(expr, |var| !active.keys().any(|key| key == var))
}

fn subquery_mentions_active_or_star(
    query: &Query,
    active: &HashMap<SmallName, ConstBinding>,
) -> bool {
    let mut has_star = false;
    relate_ir::walk_query(query, &mut |_| {}, &mut |expr| {
        if matches!(expr, Expr::Star) {
            has_star = true;
        }
    });
    if has_star {
        return true;
    }
    let mut vars = BTreeSet::new();
    relate_ir::exists_outer_vars(query, &mut vars);
    vars.iter().any(|var| active.contains_key(var))
}

#[cfg(test)]
#[path = "const_with_tests.rs"]
mod tests;
