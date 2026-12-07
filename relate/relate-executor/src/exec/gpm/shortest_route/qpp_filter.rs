//! Prepared inner-node, edge-admission, and group-variable helpers for 1-hop
//! QPP units executed on the shortest route.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use relate_core::{NodeId, RelId, Result, Value};
use relate_ir::{Expr, NodePattern, RelPattern};

use crate::ctx::ExecCtx;
use crate::eval::bytecode::{NodeBytecode, PreparedBytecode};
use crate::eval::{expr_vars, predicate_holds};
use crate::exec::candidates::node_ok;
use crate::exec::gpm::gpm_bind_node;
use crate::exec::kernels::program::InternedLabels;
use crate::exec::pushdown::conjuncts_hold;
use crate::pattern_walk::{bind_node_stub, bind_rel_stub};
use crate::row::Row;
use crate::shortest::{path_from_trail, EdgeAdmission};
use crate::ExecGraph;

use super::guard::{vars_read_only_own, InnerNode, InnerPlan, QppInner};
use super::memoised_verdicts;
#[cfg(test)]
use super::note_qpp_plan;

/// Lazy bytecode state: unparsed constants until the first candidate
/// actually reaches this node's property evaluation, matching walker error
/// semantics when zero interior nodes are visited.
struct LazyBytecode {
    code: NodeBytecode,
    prep: Option<PreparedBytecode<'static>>,
}

impl LazyBytecode {
    fn new(code: NodeBytecode) -> Self {
        Self { code, prep: None }
    }

    fn admits(&mut self, ctx: ExecCtx<'_>, id: NodeId) -> Result<bool> {
        let prep = match &mut self.prep {
            Some(prep) => prep,
            slot @ None => {
                *slot = Some(self.code.clone().prepare_owned(ctx)?);
                slot.as_mut().expect("assigned above")
            }
        };
        prep.admits(ctx, id)
    }
}

enum InnerNodeFilter<'a> {
    Fast {
        labels: InternedLabels<'a>,
        bytecode: Option<Box<RefCell<LazyBytecode>>>,
    },
    Fallback(&'a NodePattern, Vec<&'a Expr>),
}

impl<'a> InnerNodeFilter<'a> {
    fn prepare(ctx: ExecCtx<'a>, node: &InnerNode<'a>) -> Self {
        #[cfg(test)]
        note_qpp_plan(node.plan.kind());
        // One match over both facts. The fallback plan wins regardless
        // of label resolvability: it is produced for uncompilable
        // property maps and inline WHERE (an outer-row reference)
        // exactly as for a refused label resolve, and its predicates
        // must reach the per-row evaluation — a resolvable static
        // label never licenses the labels-only fast path. The fallback
        // is constructed once; every other arm's value is used.
        match (&node.plan, InternedLabels::resolve(ctx, node.pattern)) {
            (InnerPlan::Fallback, _) | (_, None) => {
                Self::Fallback(node.pattern, node.extra_where.clone())
            }
            (InnerPlan::LabelsOnly, Some(labels)) => Self::Fast {
                labels,
                bytecode: None,
            },
            (InnerPlan::Bytecode(code), Some(labels)) => Self::Fast {
                labels,
                bytecode: Some(Box::new(RefCell::new(LazyBytecode::new(code.clone())))),
            },
        }
    }

    /// Whether this inner node filter imposes neither labels nor predicates,
    /// so every visible graph node traversed by the search is trivially admitted.
    fn is_unconstrained(&self) -> bool {
        matches!(
            self,
            Self::Fast {
                labels,
                bytecode: None,
            } if labels.is_empty()
        )
    }

    fn admits(&self, ctx: ExecCtx<'_>, id: NodeId, row: &Row) -> Result<bool> {
        match self {
            Self::Fast { labels, bytecode } => {
                if !labels.admits(ctx.graph, id) {
                    return Ok(false);
                }
                match bytecode {
                    Some(cell) => cell.borrow_mut().admits(ctx, id),
                    None => Ok(true),
                }
            }
            Self::Fallback(np, extra) => qpp_node_ok(ctx, id, np, extra, row),
        }
    }
}

/// Prepared boundary node filters for both endpoints of a 1-hop QPP unit.
pub(super) struct QppFilters<'a> {
    head: InnerNodeFilter<'a>,
    tail: InnerNodeFilter<'a>,
}

impl<'a> QppFilters<'a> {
    pub(super) fn prepare(ctx: ExecCtx<'a>, inner: &QppInner<'a>) -> Self {
        let head = InnerNodeFilter::prepare(ctx, &inner.head);
        let tail = InnerNodeFilter::prepare(ctx, &inner.tail);
        Self { head, tail }
    }

    /// Whether neither boundary node imposes any label or predicate filter.
    pub(super) fn is_unconstrained(&self) -> bool {
        self.head.is_unconstrained() && self.tail.is_unconstrained()
    }

    /// Whether a single interior node satisfies both the inner head and inner
    /// tail filters (an interior node serves as the tail of the incoming hop
    /// and the head of the outgoing hop).
    pub(super) fn admits_node(&self, ctx: ExecCtx<'_>, id: NodeId, row: &Row) -> Result<bool> {
        self.admits_pair(ctx, id, id, row)
    }

    /// Whether `head_at` satisfies the inner head filter and `tail_at`
    /// satisfies the inner tail filter.
    pub(super) fn admits_pair(
        &self,
        ctx: ExecCtx<'_>,
        head_at: NodeId,
        tail_at: NodeId,
        row: &Row,
    ) -> Result<bool> {
        Ok(self.head.admits(ctx, head_at, row)? && self.tail.admits(ctx, tail_at, row)?)
    }
}

/// Bind group-variable lists for a 1-hop QPP's inner head and tail nodes along
/// `trail`.
pub(super) fn bind_qpp_inner(
    row: &mut Row,
    graph: &ExecGraph<'_>,
    inner: &QppInner<'_>,
    s: NodeId,
    trail: &[RelId],
) {
    if inner.head.pattern.variable.is_none() && inner.tail.pattern.variable.is_none() {
        return;
    }
    let path = path_from_trail(graph, s, trail);
    let node_vals: Vec<Value> = path
        .nodes
        .into_iter()
        .map(|n| Value::Node(n.into()))
        .collect();
    let k = trail.len();
    let heads = &node_vals[..k];
    let tails = &node_vals[1..];
    for (var, slice) in [
        (inner.head.pattern.variable.as_ref(), heads),
        (inner.tail.pattern.variable.as_ref(), tails),
    ] {
        if let Some(var) = var {
            row.insert(var.to_string(), Value::List(slice.to_vec().into()));
        }
    }
}

/// Compile a 1-hop QPP's per-hop `WHERE` conjuncts into an [`EdgeAdmission`]
/// memoised by `(head_id, rid, tail_id)`.
pub(super) fn build_edge_admission<'a>(
    ctx: ExecCtx<'a>,
    inner: &QppInner<'a>,
    rel: &'a RelPattern,
    row: &Row,
    id: u64,
) -> EdgeAdmission<'a> {
    let head_var = inner.head.pattern.variable.as_ref();
    let rel_var = rel.variable.as_ref();
    let tail_var = inner.tail.pattern.variable.as_ref();
    let own_binders: Vec<_> = [head_var, rel_var, tail_var]
        .into_iter()
        .flatten()
        .collect();
    let row_invariant = inner.edge_where.iter().all(|expr| {
        if !crate::eval::row_stable(expr) {
            return false;
        }
        let mut vars = HashSet::new();
        expr_vars(expr, &mut vars);
        vars_read_only_own(&vars, &own_binders)
    });
    let head_name = head_var.map(|v| v.to_string());
    let rel_name = rel_var.map(|v| v.to_string());
    let tail_name = tail_var.map(|v| v.to_string());
    let edge_where = inner.edge_where.clone();
    let base_row = row.clone();
    let memo = memoised_verdicts(move |(head_id, rid, tail_id): (NodeId, RelId, NodeId)| {
        let mut probe = base_row.clone();
        if let Some(ref name) = head_name {
            probe.insert(name.clone(), bind_node_stub(ctx.graph, head_id));
        }
        if let Some(ref name) = rel_name {
            probe.insert(name.clone(), bind_rel_stub(ctx.graph, rid));
        }
        if let Some(ref name) = tail_name {
            probe.insert(name.clone(), bind_node_stub(ctx.graph, tail_id));
        }
        conjuncts_hold(ctx.graph, &probe, &edge_where, ctx.params)
    });
    EdgeAdmission::new(
        Rc::new(move |head_id, rid, tail_id| memo((head_id, rid, tail_id))),
        row_invariant,
        id,
    )
}

/// Evaluate a 1-hop QPP inner node pattern (labels, property map, optional
/// inline `WHERE`, and any promoted QPP-level `WHERE` conjuncts) against `id`
/// using general tree evaluation.
fn qpp_node_ok(
    ctx: ExecCtx<'_>,
    id: NodeId,
    np: &NodePattern,
    extra: &[&Expr],
    row: &Row,
) -> Result<bool> {
    if !node_ok(ctx.graph, id, np, row, ctx.params)? {
        return Ok(false);
    }
    if np.where_clause.is_none() && extra.is_empty() {
        return Ok(true);
    }
    let mut probe = row.clone();
    if !gpm_bind_node(ctx.graph, np, id, &mut probe) {
        return Ok(false);
    }
    if let Some(where_expr) = &np.where_clause {
        if !predicate_holds(ctx.graph, &probe, where_expr, ctx.params)? {
            return Ok(false);
        }
    }
    conjuncts_hold(ctx.graph, &probe, extra, ctx.params)
}
