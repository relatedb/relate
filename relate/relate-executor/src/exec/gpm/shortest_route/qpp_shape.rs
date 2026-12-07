//! The inner shape of a routed 1-hop quantified path pattern
//! `((head)-[rel]-(tail)){m,n}`: its boundary nodes and its group `WHERE`
//! partitioned by the elements each conjunct reads.

use std::collections::HashSet;

use relate_ir::{
    label_expr_vars, Expr, NodePattern, PathPattern, PatternElement, QuantifiedPathPattern,
    RelPattern,
};
use relate_names::SmallName;

use crate::eval::expr_vars;
use crate::pattern_walk::{
    rel_predicates_admissible, vars_read_only_own, vars_read_only_own_or_bound,
};
use crate::row::{row_bound, Row};

/// An inner boundary node pattern paired with the group `WHERE` conjuncts
/// that read only this node.
#[derive(Clone)]
pub(super) struct InnerNode<'p> {
    pub(super) pattern: &'p NodePattern,
    pub(super) extra_where: Vec<&'p Expr>,
}

impl<'p> InnerNode<'p> {
    fn new(pattern: &'p NodePattern, extra_where: Vec<&'p Expr>) -> Self {
        Self {
            pattern,
            extra_where,
        }
    }

    pub(super) fn row_invariant(&self) -> bool {
        let np = self.pattern;
        np.labels_serve_by_name()
            && np
                .properties
                .iter()
                .chain(np.where_clause.iter())
                .chain(self.extra_where.iter().copied())
                .all(crate::eval::row_stable)
            && vars_read_only_own(
                &node_inline_vars(np, &self.extra_where),
                np.variable.as_ref(),
            )
    }
}

/// Which element of a 1-hop QPP a group variable names.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum QppElem {
    Head,
    Rel,
    Tail,
}

/// The variables of a 1-hop QPP's three elements.
#[derive(Clone, Copy)]
pub(super) struct QppVars<'p> {
    pub(super) head: Option<&'p SmallName>,
    pub(super) rel: Option<&'p SmallName>,
    pub(super) tail: Option<&'p SmallName>,
}

impl QppVars<'_> {
    /// The element `name` is the variable of, if any.
    pub(super) fn elem_of(&self, name: &str) -> Option<QppElem> {
        [
            (self.head, QppElem::Head),
            (self.rel, QppElem::Rel),
            (self.tail, QppElem::Tail),
        ]
        .into_iter()
        .find_map(|(var, elem)| var.is_some_and(|v| v == name).then_some(elem))
    }
}

/// Inner boundary node patterns of a 1-hop quantified path
/// pattern `((head)-[rel]-(tail)){m,n}`.
#[derive(Clone)]
pub(super) struct QppInner<'p> {
    pub(super) vars: QppVars<'p>,
    pub(super) head: InnerNode<'p>,
    pub(super) tail: InnerNode<'p>,
    pub(super) extra_rel: Vec<&'p Expr>,
    pub(super) const_conjuncts: Vec<&'p Expr>,
    pub(super) step_conjuncts: Vec<&'p Expr>,
}

impl<'p> QppInner<'p> {
    /// Match and validate a general 1-hop QPP element
    /// `((head)-[rel]-(tail)){m,n}` eligible for shortest-route search with
    /// interior pruning.
    pub(super) fn decode(
        path: &'p PathPattern,
        start: &'p NodePattern,
        end: &'p NodePattern,
        qpp: &'p QuantifiedPathPattern,
        row: &Row,
    ) -> Option<(&'p RelPattern, Self)> {
        if qpp.subpath_variable.is_some() {
            return None;
        }
        let [PatternElement::Node(head), PatternElement::Relationship(rel), PatternElement::Node(tail)] =
            qpp.elements.as_slice()
        else {
            return None;
        };
        if rel.var_length
            // ADR-0776: the same per-relationship decidability the outer hop
            // gate applies — an inner rel `WHERE`/property map rides the
            // admission when decidable, the walk otherwise.
            || !rel_predicates_admissible(rel, row)
            || !qpp_inner_compatible(path, start, rel, end, head, tail, row)
        {
            return None;
        }
        Some((rel, partition_qpp_where(qpp, head, rel, tail, row)?))
    }
}

/// Which of a 1-hop QPP's elements one group `WHERE` conjunct reads.
enum Reads {
    None,
    One(QppElem),
    Multi,
}

/// Split the group `WHERE`'s top-level conjuncts by the elements they read.
fn partition_qpp_where<'p>(
    qpp: &'p QuantifiedPathPattern,
    head: &'p NodePattern,
    rel: &'p RelPattern,
    tail: &'p NodePattern,
    row: &Row,
) -> Option<QppInner<'p>> {
    let vars = QppVars {
        head: head.variable.as_ref(),
        rel: rel.variable.as_ref(),
        tail: tail.variable.as_ref(),
    };
    let (mut heads, mut tails) = (Vec::new(), Vec::new());
    let (mut extra_rel, mut const_conjuncts, mut step_conjuncts) =
        (Vec::new(), Vec::new(), Vec::new());
    let mut conjuncts = Vec::new();
    if let Some(where_expr) = &qpp.where_clause {
        crate::exec::pushdown::and_conjuncts(where_expr, &mut conjuncts);
    }
    let bound = row_bound(row);
    for expr in conjuncts {
        let mut names = HashSet::new();
        expr_vars(expr, &mut names);
        let mut reads = Reads::None;
        for name in &names {
            let elem = match vars.elem_of(name) {
                Some(elem) => elem,
                None if bound(name.as_str()) => continue,
                None => return None,
            };
            reads = match reads {
                Reads::None => Reads::One(elem),
                Reads::One(seen) if seen == elem => Reads::One(seen),
                Reads::One(_) | Reads::Multi => Reads::Multi,
            };
        }
        match reads {
            Reads::One(QppElem::Head) => heads.push(expr),
            Reads::One(QppElem::Rel) => extra_rel.push(expr),
            Reads::One(QppElem::Tail) => tails.push(expr),
            Reads::None if crate::eval::row_stable(expr) => const_conjuncts.push(expr),
            Reads::None | Reads::Multi => step_conjuncts.push(expr),
        }
    }
    Some(QppInner {
        vars,
        head: InnerNode::new(head, heads),
        tail: InnerNode::new(tail, tails),
        extra_rel,
        const_conjuncts,
        step_conjuncts,
    })
}

/// The free names an inner node pattern's property map, inline `WHERE`,
/// label expression, and `extra` conjuncts read.
fn node_inline_vars(np: &NodePattern, extra: &[&Expr]) -> HashSet<String> {
    let mut vars = HashSet::new();
    for expr in np
        .properties
        .iter()
        .chain(np.where_clause.iter())
        .chain(extra.iter().copied())
    {
        expr_vars(expr, &mut vars);
    }
    if let Some(le) = &np.label_expr {
        label_expr_vars(le, &mut vars);
    }
    vars
}

/// Whether `head` and `tail` of a 1-hop QPP are self-contained single-node
/// patterns whose group variables do not collide with each other, the outer
/// pattern, or the incoming row.
fn qpp_inner_compatible(
    path: &PathPattern,
    start: &NodePattern,
    rel: &RelPattern,
    end: &NodePattern,
    head: &NodePattern,
    tail: &NodePattern,
    row: &Row,
) -> bool {
    if head.variable.is_some() && head.variable == tail.variable {
        return false;
    }
    let collides = |v: &SmallName| {
        start.variable.as_ref() == Some(v)
            || rel.variable.as_ref() == Some(v)
            || end.variable.as_ref() == Some(v)
            || path.path_names().any(|p| p == v)
            || v.with_str(row_bound(row))
    };
    [head, tail]
        .into_iter()
        .all(|np| !np.variable.as_ref().is_some_and(collides) && reads_only_own_or_bound(np, row))
}

/// Whether an inner node pattern's expressions (properties, inline WHERE,
/// and label expression) read only its own variable or variables already bound in `row`.
fn reads_only_own_or_bound(np: &NodePattern, row: &Row) -> bool {
    vars_read_only_own_or_bound(&node_inline_vars(np, &[]), np.variable.as_ref(), row)
}
