//! Shared mutable expression-rewriting traversal over IR patterns, label
//! expressions, and `SET`/`REMOVE` items. Used by `const_with` and
//! `path_length` so neither duplicates the IR-tree descent.

use relate_ir::{
    Expr, LabelExpr, NodePattern, PathPattern, PatternElement, QuantifiedPathPattern, RelPattern,
    RemoveItem, SetItem,
};

pub(crate) fn rewrite_opt_expr(
    expr: &mut Option<Expr>,
    f: &mut impl FnMut(&mut Expr) -> bool,
) -> bool {
    match expr {
        None => true,
        Some(inner) => f(inner),
    }
}

pub(crate) fn rewrite_expr_slice(
    exprs: &mut [Expr],
    f: &mut impl FnMut(&mut Expr) -> bool,
) -> bool {
    exprs.iter_mut().all(f)
}

pub(crate) fn rewrite_label_expr(
    label_expr: &mut LabelExpr,
    f: &mut impl FnMut(&mut Expr) -> bool,
) -> bool {
    match label_expr {
        LabelExpr::Dynamic { expr, .. } => f(expr),
        LabelExpr::Not(inner) => rewrite_label_expr(inner, f),
        LabelExpr::And(items) | LabelExpr::Or(items) => {
            items.iter_mut().all(|item| rewrite_label_expr(item, f))
        }
        LabelExpr::Label(_) | LabelExpr::Wildcard => true,
    }
}

pub(crate) fn rewrite_node_pattern(
    node: &mut NodePattern,
    f: &mut impl FnMut(&mut Expr) -> bool,
) -> bool {
    node.label_expr
        .as_mut()
        .is_none_or(|le| rewrite_label_expr(le, f))
        && rewrite_opt_expr(&mut node.properties, f)
        && rewrite_opt_expr(&mut node.where_clause, f)
}

pub(crate) fn rewrite_rel_pattern(
    rel: &mut RelPattern,
    f: &mut impl FnMut(&mut Expr) -> bool,
) -> bool {
    rel.type_expr
        .as_mut()
        .is_none_or(|te| rewrite_label_expr(te, f))
        && rewrite_opt_expr(&mut rel.properties, f)
        && rewrite_opt_expr(&mut rel.where_clause, f)
}

pub(crate) fn rewrite_qpp(
    qpp: &mut QuantifiedPathPattern,
    f: &mut impl FnMut(&mut Expr) -> bool,
) -> bool {
    rewrite_elements(&mut qpp.elements, f) && rewrite_opt_expr(&mut qpp.where_clause, f)
}

pub(crate) fn rewrite_elements(
    elements: &mut [PatternElement],
    f: &mut impl FnMut(&mut Expr) -> bool,
) -> bool {
    elements.iter_mut().all(|element| match element {
        PatternElement::Node(node) => rewrite_node_pattern(node, f),
        PatternElement::Relationship(rel) => rewrite_rel_pattern(rel, f),
        PatternElement::Quantified(qpp) => rewrite_qpp(qpp, f),
    })
}

/// Rewrite every expression inside `pattern` (both compact `nodes`/`rels` and
/// `elements`, keeping them in sync when compact alternating) plus any
/// path-level `where_clause`.
pub(crate) fn rewrite_pattern_exprs(
    pattern: &mut PathPattern,
    f: &mut impl FnMut(&mut Expr) -> bool,
) -> bool {
    let compact = pattern.has_compact_alternating_elements();
    if !pattern
        .nodes
        .iter_mut()
        .all(|node| rewrite_node_pattern(node, f))
        || !pattern
            .rels
            .iter_mut()
            .all(|rel| rewrite_rel_pattern(rel, f))
    {
        return false;
    }
    if compact {
        pattern.rebuild_elements();
    } else if !rewrite_elements(&mut pattern.elements, f) {
        return false;
    }
    pattern.where_clause.as_deref_mut().is_none_or(f)
}

pub(crate) fn rewrite_set_item(
    item: &mut SetItem,
    target_ok: &mut impl FnMut(&Expr) -> bool,
    f: &mut impl FnMut(&mut Expr) -> bool,
) -> bool {
    match item {
        SetItem::Property { target, value }
        | SetItem::ReplaceAll { target, value }
        | SetItem::MergeMap { target, value }
        | SetItem::LabelsFunction { target, value, .. } => {
            target_ok(target) && f(target) && f(value)
        }
        SetItem::Labels { target, labels } => {
            target_ok(target)
                && f(target)
                && labels.iter_mut().all(|label| rewrite_label_expr(label, f))
        }
    }
}

pub(crate) fn rewrite_remove_item(
    item: &mut RemoveItem,
    target_ok: &mut impl FnMut(&Expr) -> bool,
    f: &mut impl FnMut(&mut Expr) -> bool,
) -> bool {
    match item {
        RemoveItem::Property { target } => target_ok(target) && f(target),
        RemoveItem::Labels { target, labels } => {
            target_ok(target)
                && f(target)
                && labels.iter_mut().all(|label| rewrite_label_expr(label, f))
        }
    }
}
