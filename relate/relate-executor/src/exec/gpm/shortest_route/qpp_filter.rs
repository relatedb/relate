//! 1-hop quantified path pattern (QPP) boundary node and edge filters for
//! `shortest_route`.

use std::cell::RefCell;

use relate_core::{NodeId, RelId, Result, Value};
use relate_ir::{Expr, NodePattern, RelPattern};

use crate::ctx::ExecCtx;
use crate::eval::bytecode::{NodeBytecode, PreparedBytecode};
use crate::eval::predicate_holds;
use crate::exec::candidates::node_ok;
use crate::exec::gpm::gpm_bind_node;
use crate::exec::kernels::program::InternedLabels;
use crate::pattern_walk::{bind_node_stub, bind_rel_stub};
use crate::row::Row;
use crate::shortest::path_from_trail;
use crate::ExecGraph;

use super::guard::{InnerNode, InnerPlan, QppInner};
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
    Fallback {
        pattern: &'a NodePattern,
        extra_where: Vec<&'a Expr>,
    },
}

impl<'a> InnerNodeFilter<'a> {
    fn prepare(ctx: ExecCtx<'a>, node: &InnerNode<'a>) -> Self {
        #[cfg(test)]
        note_qpp_plan(node.plan.kind());
        match &node.plan {
            InnerPlan::LabelsOnly => Self::Fast {
                labels: InternedLabels::resolve(ctx, node.pattern),
                bytecode: None,
            },
            InnerPlan::Bytecode(code) => Self::Fast {
                labels: InternedLabels::resolve(ctx, node.pattern),
                bytecode: Some(Box::new(RefCell::new(LazyBytecode::new(code.clone())))),
            },
            InnerPlan::Fallback => Self::Fallback {
                pattern: node.pattern,
                extra_where: node.extra_where.clone(),
            },
        }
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
            Self::Fallback {
                pattern,
                extra_where,
            } => qpp_node_ok(ctx, id, pattern, extra_where, row),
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

    pub(super) fn admits_endpoints(
        &self,
        ctx: ExecCtx<'_>,
        head_at: NodeId,
        tail_at: NodeId,
        row: &Row,
    ) -> Result<bool> {
        Ok(self.head.admits(ctx, head_at, row)? && self.tail.admits(ctx, tail_at, row)?)
    }
}

/// Reusable per-hop evaluator for QPP-level `WHERE` conjuncts that read the
/// relationship variable, both endpoint variables, volatile expressions, or
/// outer-row/constant expressions.
pub(super) struct QppEdgeFilter<'a> {
    head_var: Option<String>,
    rel_var: Option<String>,
    tail_var: Option<String>,
    conjuncts: Vec<&'a Expr>,
    base: Row,
    probe: RefCell<Option<Row>>,
}

impl<'a> QppEdgeFilter<'a> {
    pub(super) fn new(inner: &QppInner<'a>, rel: &'a RelPattern, row: &Row) -> Self {
        let head_var = inner
            .head
            .pattern
            .variable
            .as_ref()
            .map(ToString::to_string);
        let rel_var = rel.variable.as_ref().map(ToString::to_string);
        let tail_var = inner
            .tail
            .pattern
            .variable
            .as_ref()
            .map(ToString::to_string);
        let mut base = row.clone();
        for var in [&head_var, &rel_var, &tail_var].into_iter().flatten() {
            base.insert(var.clone(), Value::Null);
        }
        let probe = RefCell::new(Some(base.clone()));
        Self {
            head_var,
            rel_var,
            tail_var,
            conjuncts: inner.edge_where.clone(),
            base,
            probe,
        }
    }

    pub(super) fn admits(
        &self,
        ctx: ExecCtx<'_>,
        head: NodeId,
        rid: RelId,
        tail: NodeId,
    ) -> Result<bool> {
        // Take the reusable probe out of the cell before evaluating so any
        // re-entrant call (e.g. a subquery inside QPP WHERE) never double-borrows.
        let mut probe = self
            .probe
            .borrow_mut()
            .take()
            .unwrap_or_else(|| self.base.clone());
        let res = self.admits_on(&mut probe, ctx, head, rid, tail);
        *self.probe.borrow_mut() = Some(probe);
        res
    }

    fn admits_on(
        &self,
        probe: &mut Row,
        ctx: ExecCtx<'_>,
        head: NodeId,
        rid: RelId,
        tail: NodeId,
    ) -> Result<bool> {
        if let Some(var) = &self.head_var {
            *probe
                .get_mut(var)
                .expect("QppEdgeFilter: head_var pre-inserted in probe row") =
                bind_node_stub(ctx.graph, head);
        }
        if let Some(var) = &self.rel_var {
            *probe
                .get_mut(var)
                .expect("QppEdgeFilter: rel_var pre-inserted in probe row") =
                bind_rel_stub(ctx.graph, rid);
        }
        if let Some(var) = &self.tail_var {
            *probe
                .get_mut(var)
                .expect("QppEdgeFilter: tail_var pre-inserted in probe row") =
                bind_node_stub(ctx.graph, tail);
        }
        for expr in &self.conjuncts {
            if !predicate_holds(ctx.graph, probe, expr, ctx.params)? {
                return Ok(false);
            }
        }
        Ok(true)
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

/// Evaluate a 1-hop QPP inner node pattern (labels, property map, optional
/// inline `WHERE`, and promoted QPP-level conjuncts) against `id` using
/// general tree evaluation.
fn qpp_node_ok(
    ctx: ExecCtx<'_>,
    id: NodeId,
    np: &NodePattern,
    extra_where: &[&Expr],
    row: &Row,
) -> Result<bool> {
    if !node_ok(ctx.graph, id, np, row, ctx.params)? {
        return Ok(false);
    }
    if np.where_clause.is_none() && extra_where.is_empty() {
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
    for expr in extra_where {
        if !predicate_holds(ctx.graph, &probe, expr, ctx.params)? {
            return Ok(false);
        }
    }
    Ok(true)
}
