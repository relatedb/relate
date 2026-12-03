//! Length-only named path rewrite.
//!
//! When a `MATCH` or `OPTIONAL MATCH` binds a path variable `p` whose only
//! downstream uses are `length(p)`, `size(relationships(p))`, or
//! `size(nodes(p))` (with at least one such use), the executor never needs a
//! materialized `Value::Path` nor anonymous `__node`/`__trail` stubs:
//!
//! - **Case A (fixed-length non-optional `MATCH`):** every match has the exact
//!   hop count `k = pat.rels.len()`, so `length(p)` / `size(relationships(p))`
//!   folds to `k`, `size(nodes(p))` folds to `k + 1`, and `pat.variable` is
//!   cleared — unlocking unnamed-path fast paths (`MorselPipeline`, `Batch`,
//!   `HashJoin`, etc.).
//! - **Case B (bounded var-length `MATCH`, or `OPTIONAL MATCH`):** a synthetic
//!   integer variable (`pat.length_variable`) receives the traversed hop count
//!   (or `null` on an `OPTIONAL MATCH` miss), `pat.variable` is cleared,
//!   `length(p)` / `size(relationships(p))` rewrites to that variable, and
//!   `size(nodes(p))` rewrites to `<var> + 1` (preserving Cypher `null + 1 =
//!   null` propagation).
//!
//! Runs after validation on top-level entering-row-free query parts, ahead of
//! pattern ordering and match-strategy selection.

use std::collections::HashSet;

use relate_ir::{
    BinaryOp, ChildScope, Clause, Expr, LabelExpr, MapProjectionItem, MatchMode, NodePattern,
    PathPattern, PatternElement, Projection, QuantifiedPathPattern, Query, RelPattern, RemoveItem,
    SetItem,
};
use relate_names::SmallName;

enum PathLenUse {
    RelCount,
    NodeCount,
}

enum LengthReplacement {
    Const(i64),
    Var(SmallName),
}

impl LengthReplacement {
    fn expr_for(&self, use_kind: PathLenUse) -> Expr {
        match (self, use_kind) {
            (Self::Const(k), PathLenUse::RelCount) => Expr::Int(*k),
            (Self::Const(k), PathLenUse::NodeCount) => Expr::Int(*k + 1),
            (Self::Var(name), PathLenUse::RelCount) => Expr::Variable(name.clone()),
            (Self::Var(name), PathLenUse::NodeCount) => Expr::Binary {
                op: BinaryOp::Add,
                left: Box::new(Expr::Variable(name.clone())),
                right: Box::new(Expr::Int(1)),
            },
        }
    }
}

struct RewriteCtx<'a> {
    target: &'a SmallName,
    repl: &'a LengthReplacement,
    uses: usize,
}

enum DownstreamStep {
    Continue,
    ScopeEnded,
    BailOut,
}

/// Rewrite every eligible length-only named path in `clauses`.
pub(crate) fn rewrite_length_only_paths(clauses: &mut [Clause]) {
    let mut all_names = collect_all_names(clauses);
    let mut in_scope: HashSet<SmallName> = HashSet::new();

    for idx in 0..clauses.len() {
        if let Clause::Match {
            optional,
            match_mode,
            patterns,
            search,
            ..
        } = &clauses[idx]
        {
            if search.is_none() {
                let optional = *optional;
                let match_mode = *match_mode;
                let pat_count = patterns.len();
                for pat_idx in 0..pat_count {
                    try_rewrite_pattern(
                        &mut clauses[idx..],
                        pat_idx,
                        optional,
                        match_mode,
                        &in_scope,
                        &mut all_names,
                    );
                }
            }
        }
        advance_scope(&clauses[idx], &mut in_scope);
    }
}

fn try_rewrite_pattern(
    tail: &mut [Clause],
    pat_idx: usize,
    optional: bool,
    match_mode: MatchMode,
    in_scope: &HashSet<SmallName>,
    all_names: &mut HashSet<String>,
) {
    let (path_var, replacement) = {
        let Clause::Match { patterns, .. } = &tail[0] else {
            return;
        };
        let pat = &patterns[pat_idx];
        let Some(path_var) = pat.variable.clone() else {
            return;
        };
        if !pattern_is_candidate(pat, &path_var, patterns, pat_idx, in_scope) {
            return;
        }
        let Some(replacement) = choose_replacement(pat, &path_var, optional, match_mode, all_names)
        else {
            return;
        };
        (path_var, replacement)
    };

    let mut work = tail.to_vec();
    let mut ctx = RewriteCtx {
        target: &path_var,
        repl: &replacement,
        uses: 0,
    };

    if let Clause::Match {
        patterns,
        where_clause,
        ..
    } = &mut work[0]
    {
        for pat in patterns.iter_mut() {
            if !rewrite_pattern_exprs(pat, &mut ctx) {
                return;
            }
        }
        if !rewrite_opt_expr(where_clause, &mut ctx) {
            return;
        }
    }

    for clause in &mut work[1..] {
        match rewrite_downstream_clause(clause, &mut ctx) {
            DownstreamStep::Continue => {}
            DownstreamStep::ScopeEnded => break,
            DownstreamStep::BailOut => return,
        }
    }

    // Leave unused path variables untouched so their existing plan shape is
    // preserved.
    if ctx.uses == 0 {
        return;
    }

    if let Clause::Match { patterns, .. } = &mut work[0] {
        patterns[pat_idx].variable = None;
        if let LengthReplacement::Var(ref synth) = replacement {
            patterns[pat_idx].length_variable = Some(Box::new(synth.clone()));
            all_names.insert(synth.to_string());
        }
    }
    tail.clone_from_slice(&work);
}

fn pattern_is_candidate(
    pat: &PathPattern,
    path_var: &SmallName,
    all_patterns: &[PathPattern],
    pat_idx: usize,
    in_scope: &HashSet<SmallName>,
) -> bool {
    if pat.subpath_variable.is_some()
        || pat.length_variable.is_some()
        || pat.selector.is_some()
        || pat.mode.is_some()
        || pat.where_clause.is_some()
        || pat.is_shortest_path_function
        || pat.nodes.is_empty()
        || pat.nodes.len() != pat.rels.len() + 1
        || in_scope.contains(path_var)
    {
        return false;
    }
    if pat
        .nodes
        .iter()
        .any(|n| n.variable.as_ref() == Some(path_var))
        || pat
            .rels
            .iter()
            .any(|r| r.variable.as_ref() == Some(path_var))
    {
        return false;
    }
    for (idx, other) in all_patterns.iter().enumerate() {
        if idx != pat_idx && pattern_binds(other, path_var) {
            return false;
        }
    }
    true
}

fn choose_replacement(
    pat: &PathPattern,
    path_var: &SmallName,
    optional: bool,
    match_mode: MatchMode,
    all_names: &HashSet<String>,
) -> Option<LengthReplacement> {
    let all_fixed = pat.rels.iter().all(|r| !r.var_length && !r.quantified);
    if all_fixed && !optional {
        return Some(LengthReplacement::Const(pat.rels.len() as i64));
    }
    if match_mode == MatchMode::RepeatableElements {
        return None;
    }
    let has_inline_where = pat.nodes.iter().any(|n| n.where_clause.is_some())
        || pat.rels.iter().any(|r| r.where_clause.is_some());
    if has_inline_where {
        return None;
    }
    if !pat
        .rels
        .iter()
        .all(|r| !r.quantified && (!r.var_length || r.max_hops.is_some()))
    {
        return None;
    }
    Some(LengthReplacement::Var(mint_length_var(path_var, all_names)))
}

fn mint_length_var(path_var: &SmallName, existing: &HashSet<String>) -> SmallName {
    let base = path_var.with_str(|text| format!("__plen_{text}"));
    if !existing.contains(&base) {
        return SmallName::from_name(&base);
    }
    let mut suffix = 1usize;
    loop {
        let candidate = format!("{base}_{suffix}");
        if !existing.contains(&candidate) {
            return SmallName::from_name(&candidate);
        }
        suffix += 1;
    }
}

fn rewrite_downstream_clause(clause: &mut Clause, ctx: &mut RewriteCtx<'_>) -> DownstreamStep {
    match clause {
        Clause::Match {
            patterns,
            where_clause,
            search,
            ..
        } => {
            if search.is_some()
                || patterns.iter().any(|p| pattern_binds(p, ctx.target))
                || !patterns.iter_mut().all(|p| rewrite_pattern_exprs(p, ctx))
                || !rewrite_opt_expr(where_clause, ctx)
            {
                return DownstreamStep::BailOut;
            }
            DownstreamStep::Continue
        }
        Clause::With {
            items,
            group_by,
            order,
            skip,
            limit,
            where_clause,
            ..
        } => {
            if !rewrite_projection_clause(items, group_by, order, skip, limit, where_clause, ctx) {
                return DownstreamStep::BailOut;
            }
            DownstreamStep::ScopeEnded
        }
        Clause::Return {
            items,
            group_by,
            order,
            skip,
            limit,
            ..
        } => {
            let mut no_where = None;
            if !rewrite_projection_clause(items, group_by, order, skip, limit, &mut no_where, ctx) {
                return DownstreamStep::BailOut;
            }
            DownstreamStep::ScopeEnded
        }
        Clause::Unwind { expression, alias } => {
            if alias == ctx.target || !rewrite_expr_in_place(expression, ctx) {
                return DownstreamStep::BailOut;
            }
            DownstreamStep::Continue
        }
        Clause::LoadCsv { url, variable, .. } => {
            if variable == ctx.target || !rewrite_expr_in_place(url, ctx) {
                return DownstreamStep::BailOut;
            }
            DownstreamStep::Continue
        }
        Clause::Create { patterns } => {
            if patterns.iter().any(|p| pattern_binds(p, ctx.target))
                || !patterns.iter_mut().all(|p| rewrite_pattern_exprs(p, ctx))
            {
                return DownstreamStep::BailOut;
            }
            DownstreamStep::Continue
        }
        Clause::Merge {
            pattern,
            on_create,
            on_match,
        } => {
            if pattern_binds(pattern, ctx.target)
                || !rewrite_pattern_exprs(pattern, ctx)
                || !on_create.iter_mut().all(|item| rewrite_set_item(item, ctx))
                || !on_match.iter_mut().all(|item| rewrite_set_item(item, ctx))
            {
                return DownstreamStep::BailOut;
            }
            DownstreamStep::Continue
        }
        Clause::Set { items } => {
            if !items.iter_mut().all(|item| rewrite_set_item(item, ctx)) {
                return DownstreamStep::BailOut;
            }
            DownstreamStep::Continue
        }
        Clause::Remove { items } => {
            if !items.iter_mut().all(|item| rewrite_remove_item(item, ctx)) {
                return DownstreamStep::BailOut;
            }
            DownstreamStep::Continue
        }
        Clause::Delete { expressions, .. } => {
            if !expressions
                .iter_mut()
                .all(|expr| rewrite_expr_in_place(expr, ctx))
            {
                return DownstreamStep::BailOut;
            }
            DownstreamStep::Continue
        }
        Clause::Finish => DownstreamStep::Continue,
        Clause::Call { .. }
        | Clause::CallSubquery { .. }
        | Clause::Foreach { .. }
        | Clause::Conditional { .. }
        | Clause::Catalog(_)
        | Clause::CreateIndex { .. }
        | Clause::DropIndex { .. }
        | Clause::ShowIndexes
        | Clause::Use { .. } => DownstreamStep::BailOut,
    }
}

fn rewrite_projection_clause(
    items: &mut [Projection],
    group_by: &mut Option<Vec<Expr>>,
    order: &mut [relate_ir::OrderItem],
    skip: &mut Option<Expr>,
    limit: &mut Option<Expr>,
    where_clause: &mut Option<Expr>,
    ctx: &mut RewriteCtx<'_>,
) -> bool {
    if items.iter().any(|item| matches!(item.expr, Expr::Star)) {
        return false;
    }
    let shadows_target = items
        .iter()
        .enumerate()
        .any(|(index, item)| ctx.target.with_str(|t| item.output_name(index) == t));
    if shadows_target && group_by.is_some() {
        return false;
    }
    for (index, item) in items.iter_mut().enumerate() {
        if item.alias.is_none() && expr_mentions(&item.expr, ctx.target) {
            item.alias = Some(SmallName::from_name(&item.output_name(index)));
        }
        if !rewrite_expr_in_place(&mut item.expr, ctx) {
            return false;
        }
    }
    if let Some(keys) = group_by.as_deref_mut() {
        if !keys.iter_mut().all(|expr| rewrite_expr_in_place(expr, ctx)) {
            return false;
        }
    }
    if !rewrite_opt_expr(skip, ctx) || !rewrite_opt_expr(limit, ctx) {
        return false;
    }
    if !shadows_target {
        if !order
            .iter_mut()
            .all(|item| rewrite_expr_in_place(&mut item.expr, ctx))
        {
            return false;
        }
        if !rewrite_opt_expr(where_clause, ctx) {
            return false;
        }
    }
    true
}

fn rewrite_set_item(item: &mut SetItem, ctx: &mut RewriteCtx<'_>) -> bool {
    match item {
        SetItem::Property { target: lhs, value }
        | SetItem::ReplaceAll { target: lhs, value }
        | SetItem::MergeMap { target: lhs, value }
        | SetItem::LabelsFunction {
            target: lhs, value, ..
        } => rewrite_write_target(lhs, ctx) && rewrite_expr_in_place(value, ctx),
        SetItem::Labels {
            target: lhs,
            labels,
        } => {
            rewrite_write_target(lhs, ctx)
                && labels
                    .iter_mut()
                    .all(|label| rewrite_label_expr(label, ctx))
        }
    }
}

fn rewrite_remove_item(item: &mut RemoveItem, ctx: &mut RewriteCtx<'_>) -> bool {
    match item {
        RemoveItem::Property { target: lhs } => rewrite_write_target(lhs, ctx),
        RemoveItem::Labels {
            target: lhs,
            labels,
        } => {
            rewrite_write_target(lhs, ctx)
                && labels
                    .iter_mut()
                    .all(|label| rewrite_label_expr(label, ctx))
        }
    }
}

fn rewrite_write_target(lhs: &mut Expr, ctx: &mut RewriteCtx<'_>) -> bool {
    relate_ir::root_variable(lhs) != Some(ctx.target) && rewrite_expr_in_place(lhs, ctx)
}

fn rewrite_pattern_exprs(pattern: &mut PathPattern, ctx: &mut RewriteCtx<'_>) -> bool {
    rewrite_elements(&mut pattern.elements, ctx)
        && pattern
            .nodes
            .iter_mut()
            .all(|node| rewrite_node_pattern(node, ctx))
        && pattern
            .rels
            .iter_mut()
            .all(|rel| rewrite_rel_pattern(rel, ctx))
        && pattern
            .where_clause
            .as_deref_mut()
            .is_none_or(|expr| rewrite_expr_in_place(expr, ctx))
}

fn rewrite_elements(elements: &mut [PatternElement], ctx: &mut RewriteCtx<'_>) -> bool {
    elements.iter_mut().all(|element| match element {
        PatternElement::Node(node) => rewrite_node_pattern(node, ctx),
        PatternElement::Relationship(rel) => rewrite_rel_pattern(rel, ctx),
        PatternElement::Quantified(qpp) => rewrite_qpp(qpp, ctx),
    })
}

fn rewrite_qpp(qpp: &mut QuantifiedPathPattern, ctx: &mut RewriteCtx<'_>) -> bool {
    rewrite_elements(&mut qpp.elements, ctx) && rewrite_opt_expr(&mut qpp.where_clause, ctx)
}

fn rewrite_node_pattern(node: &mut NodePattern, ctx: &mut RewriteCtx<'_>) -> bool {
    node.label_expr
        .as_mut()
        .is_none_or(|le| rewrite_label_expr(le, ctx))
        && rewrite_opt_expr(&mut node.properties, ctx)
        && rewrite_opt_expr(&mut node.where_clause, ctx)
}

fn rewrite_rel_pattern(rel: &mut RelPattern, ctx: &mut RewriteCtx<'_>) -> bool {
    rel.type_expr
        .as_mut()
        .is_none_or(|te| rewrite_label_expr(te, ctx))
        && rewrite_opt_expr(&mut rel.properties, ctx)
        && rewrite_opt_expr(&mut rel.where_clause, ctx)
}

fn rewrite_label_expr(label_expr: &mut LabelExpr, ctx: &mut RewriteCtx<'_>) -> bool {
    match label_expr {
        LabelExpr::Dynamic { expr, .. } => rewrite_expr_in_place(expr, ctx),
        LabelExpr::Not(inner) => rewrite_label_expr(inner, ctx),
        LabelExpr::And(items) | LabelExpr::Or(items) => {
            items.iter_mut().all(|item| rewrite_label_expr(item, ctx))
        }
        LabelExpr::Label(_) | LabelExpr::Wildcard => true,
    }
}

fn rewrite_opt_expr(expr: &mut Option<Expr>, ctx: &mut RewriteCtx<'_>) -> bool {
    match expr {
        None => true,
        Some(inner) => rewrite_expr_in_place(inner, ctx),
    }
}

fn rewrite_expr_in_place(expr: &mut Expr, ctx: &mut RewriteCtx<'_>) -> bool {
    let Some(next) = rewrite_expr(expr, ctx) else {
        return false;
    };
    *expr = next;
    true
}

fn classify_path_len_use(expr: &Expr, target: &SmallName) -> Option<PathLenUse> {
    let Expr::Function {
        name,
        distinct: false,
        args,
    } = expr
    else {
        return None;
    };
    let [arg] = args.as_slice() else {
        return None;
    };
    if name.with_str(|s| s.eq_ignore_ascii_case("length")) {
        return matches!(arg, Expr::Variable(v) if v == target).then_some(PathLenUse::RelCount);
    }
    if name.with_str(|s| s.eq_ignore_ascii_case("size")) {
        let Expr::Function {
            name: inner_name,
            distinct: false,
            args: inner_args,
        } = arg
        else {
            return None;
        };
        let [Expr::Variable(v)] = inner_args.as_slice() else {
            return None;
        };
        if v != target {
            return None;
        }
        if inner_name.with_str(|s| s.eq_ignore_ascii_case("relationships")) {
            return Some(PathLenUse::RelCount);
        }
        if inner_name.with_str(|s| s.eq_ignore_ascii_case("nodes")) {
            return Some(PathLenUse::NodeCount);
        }
    }
    None
}

/// Scope-respecting expression check and rewrite. Returns `None` if `target`
/// is referenced anywhere outside `length(p)` / `size(relationships(p))` /
/// `size(nodes(p))`.
fn rewrite_expr(expr: &Expr, ctx: &mut RewriteCtx<'_>) -> Option<Expr> {
    if let Some(use_kind) = classify_path_len_use(expr, ctx.target) {
        ctx.uses += 1;
        return Some(ctx.repl.expr_for(use_kind));
    }
    match expr {
        Expr::Variable(name) if name == ctx.target => None,
        Expr::MapProjection { expr: base, items } => {
            let base = Box::new(rewrite_expr(base, ctx)?);
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    MapProjectionItem::KeyValue { key, value } => {
                        out.push(MapProjectionItem::KeyValue {
                            key: key.clone(),
                            value: rewrite_expr(value, ctx)?,
                        });
                    }
                    MapProjectionItem::Variable { name } => {
                        if name == ctx.target {
                            return None;
                        }
                        out.push(MapProjectionItem::Variable { name: name.clone() });
                    }
                    MapProjectionItem::Property { .. } | MapProjectionItem::AllProperties => {
                        out.push(item.clone());
                    }
                }
            }
            Some(Expr::MapProjection {
                expr: base,
                items: out,
            })
        }
        Expr::PatternPred { path } => {
            if pattern_binds(path, ctx.target) {
                return None;
            }
            let mut cloned = path.clone();
            if !rewrite_pattern_exprs(&mut cloned, ctx) {
                return None;
            }
            Some(Expr::PatternPred { path: cloned })
        }
        Expr::ShortestPath { all, path } => {
            if pattern_binds(path, ctx.target) {
                return None;
            }
            let mut cloned = path.clone();
            if !rewrite_pattern_exprs(&mut cloned, ctx) {
                return None;
            }
            Some(Expr::ShortestPath {
                all: *all,
                path: cloned,
            })
        }
        Expr::ExistsSubquery { query }
        | Expr::CountSubquery { query }
        | Expr::CollectSubquery { query, .. } => {
            if subquery_mentions_or_star(query, ctx.target) {
                return None;
            }
            Some(expr.clone())
        }
        other => {
            debug_assert!(
                !other.is_scope_bearing(),
                "unhandled scope-bearing variant in path_length::rewrite_expr: {other:?}"
            );
            relate_ir::try_map_scope_children(other, &mut |child, scope| match scope {
                ChildScope::Enclosing => rewrite_expr(child, ctx).ok_or(()),
                ChildScope::Element(bound) => {
                    if bound.iter().any(|b| b == ctx.target) {
                        Ok(child.clone())
                    } else {
                        rewrite_expr(child, ctx).ok_or(())
                    }
                }
            })
            .ok()
        }
    }
}

fn expr_mentions(expr: &Expr, target: &SmallName) -> bool {
    !relate_ir::all_vars_satisfy(expr, |var| target != var)
}

fn subquery_mentions_or_star(query: &Query, target: &SmallName) -> bool {
    let hit = std::cell::Cell::new(false);
    relate_ir::walk_query(
        query,
        &mut |clause| {
            for_each_clause_binding(clause, &mut |name| {
                if name == target {
                    hit.set(true);
                }
            });
        },
        &mut |expr| match expr {
            Expr::Star => hit.set(true),
            Expr::Variable(v) if v == target => hit.set(true),
            Expr::MapProjection { items, .. }
                if relate_ir::map_projection_shorthand_names(items).any(|name| name == target) =>
            {
                hit.set(true);
            }
            _ => {}
        },
    );
    hit.get()
}

fn for_each_clause_binding(clause: &Clause, sink: &mut impl FnMut(&SmallName)) {
    match clause {
        Clause::Match {
            patterns, search, ..
        } => {
            for pat in patterns {
                for_each_pattern_binding(pat, sink);
            }
            if let Some(score) = search.as_deref().and_then(|s| s.score_var.as_ref()) {
                sink(score);
            }
        }
        Clause::Create { patterns } => {
            for pat in patterns {
                for_each_pattern_binding(pat, sink);
            }
        }
        Clause::Merge { pattern, .. } => for_each_pattern_binding(pattern, sink),
        Clause::Unwind { alias, .. } => sink(alias),
        Clause::LoadCsv { variable, .. } => sink(variable),
        Clause::Foreach { variable, .. } => sink(variable),
        Clause::Call { yield_items, .. } => {
            for (name, alias) in yield_items.items() {
                sink(alias.as_ref().unwrap_or(name));
            }
        }
        Clause::With { items, .. } | Clause::Return { items, .. } => {
            for item in items {
                if let Some(alias) = &item.alias {
                    sink(alias);
                }
            }
        }
        _ => {}
    }
}

fn for_each_pattern_binding(pattern: &PathPattern, sink: &mut impl FnMut(&SmallName)) {
    for name in pattern.path_names() {
        sink(name);
    }
    if let Some(name) = pattern.length_variable.as_deref() {
        sink(name);
    }
    for n in &pattern.nodes {
        if let Some(v) = &n.variable {
            sink(v);
        }
    }
    for r in &pattern.rels {
        if let Some(v) = &r.variable {
            sink(v);
        }
    }
    relate_ir::walk_pattern_elements(&pattern.elements, &mut |payload| {
        if let Some(v) = payload.variable() {
            sink(v);
        }
    });
}

fn pattern_binds(pattern: &PathPattern, target: &SmallName) -> bool {
    let mut found = false;
    for_each_pattern_binding(pattern, &mut |name| {
        if name == target {
            found = true;
        }
    });
    found
}

fn collect_all_names(clauses: &[Clause]) -> HashSet<String> {
    let names = std::cell::RefCell::new(HashSet::new());
    let query = Query {
        parts: vec![relate_ir::SingleQuery {
            clauses: clauses.to_vec(),
        }],
        union_all: Vec::new(),
        next: None,
    };
    relate_ir::walk_query(
        &query,
        &mut |clause| {
            for_each_clause_binding(clause, &mut |binding| {
                names.borrow_mut().insert(binding.to_string());
            });
        },
        &mut |expr| match expr {
            Expr::Variable(v) => {
                names.borrow_mut().insert(v.to_string());
            }
            Expr::MapProjection { items, .. } => {
                let mut set = names.borrow_mut();
                for name in relate_ir::map_projection_shorthand_names(items) {
                    set.insert(name.to_string());
                }
            }
            _ => {}
        },
    );
    names.into_inner()
}

fn advance_scope(clause: &Clause, in_scope: &mut HashSet<SmallName>) {
    match clause {
        Clause::Match {
            patterns, search, ..
        } => {
            for pat in patterns {
                add_pattern_bindings(pat, in_scope);
            }
            if let Some(score) = search.as_deref().and_then(|s| s.score_var.as_ref()) {
                in_scope.insert(score.clone());
            }
        }
        Clause::Create { patterns } => {
            for pat in patterns {
                add_pattern_bindings(pat, in_scope);
            }
        }
        Clause::Merge { pattern, .. } => add_pattern_bindings(pattern, in_scope),
        Clause::Unwind { alias, .. } => {
            in_scope.insert(alias.clone());
        }
        Clause::LoadCsv { variable, .. } => {
            in_scope.insert(variable.clone());
        }
        Clause::With { items, .. } => {
            let has_star = items.iter().any(|item| matches!(item.expr, Expr::Star));
            if !has_star {
                in_scope.clear();
            }
            for (index, item) in items.iter().enumerate() {
                if !matches!(item.expr, Expr::Star) {
                    in_scope.insert(SmallName::from_name(&item.output_name(index)));
                }
            }
        }
        Clause::Return { .. } => {
            in_scope.clear();
        }
        Clause::Call { yield_items, .. } => {
            for (name, alias) in yield_items.items() {
                in_scope.insert(alias.as_ref().unwrap_or(name).clone());
            }
        }
        Clause::CallSubquery { query, .. } => {
            collect_query_bindings(query, in_scope);
        }
        Clause::Conditional {
            branches,
            else_query,
        } => {
            for (_, body) in branches {
                collect_query_bindings(body, in_scope);
            }
            if let Some(body) = else_query {
                collect_query_bindings(body, in_scope);
            }
        }
        _ => {}
    }
}

fn collect_query_bindings(query: &Query, out: &mut HashSet<SmallName>) {
    for part in &query.parts {
        for clause in &part.clauses {
            advance_scope(clause, out);
        }
    }
    if let Some(next) = &query.next {
        collect_query_bindings(next, out);
    }
}

fn add_pattern_bindings(pattern: &PathPattern, out: &mut HashSet<SmallName>) {
    for name in pattern.path_names() {
        out.insert(name.clone());
    }
    if let Some(name) = pattern.length_variable.as_deref() {
        out.insert(name.clone());
    }
    for n in &pattern.nodes {
        if let Some(v) = &n.variable {
            out.insert(v.clone());
        }
    }
    for r in &pattern.rels {
        if let Some(v) = &r.variable {
            out.insert(v.clone());
        }
    }
    relate_ir::walk_pattern_elements(&pattern.elements, &mut |payload| {
        if let Some(v) = payload.variable() {
            out.insert(v.clone());
        }
    });
}

#[cfg(test)]
#[path = "path_length_tests.rs"]
mod tests;
