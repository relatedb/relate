use std::cell::{OnceCell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use relate_core::{NodeId, RelId, Result, Value};
use relate_ir::{pattern_prop_key, Expr, NodePattern};
use relate_names::NamedToken;

use crate::ctx::ExecCtx;
use crate::eval::bytecode::{NodeBytecode, PreparedBytecode};
use crate::eval::{bound_is_row_invariant, expr_vars, predicate_holds};
use crate::exec::candidates::node_ok;
use crate::exec::gpm::gpm_bind_candidate_row;
use crate::exec::kernels::program::InternedLabels;
use crate::exec::pushdown::conjuncts_hold;
use crate::pattern_walk::{bind_node_stub, bind_rel_stub, vars_read_only_matching};
use crate::row::Row;
use crate::shortest::{path_from_trail, AdmissionCheck, InteriorAdmission, Step, StepAdmission};
use crate::ExecGraph;

#[cfg(test)]
use super::note_qpp_plan;
use super::qpp_shape::{InnerNode, QppInner};
use super::{memoised_verdicts, RouteCaches};

/// Which arm a 1-hop QPP inner node filter compiled to — the test tag
/// the plan-shape assertions read.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InnerPlanKind {
    LabelsOnly,
    Bytecode,
    Fallback,
}

/// One 1-hop QPP inner node's admission: interned labels alone, labels
/// plus `NodeBytecode` (ADR-0720) for the property map, inline `WHERE`
/// and the group `WHERE` conjuncts reading only this node — prepared on
/// the first candidate that reaches it, so a search visiting no interior
/// node raises no constant-evaluation error, as the walker does — or
/// general tree evaluation when they do not compile.
enum InnerNodeFilter<'a> {
    Labels(InternedLabels<'a>),
    Bytecode {
        labels: InternedLabels<'a>,
        code: NodeBytecode,
        prepared: Box<OnceCell<RefCell<PreparedBytecode<'static>>>>,
    },
    Fallback {
        pattern: &'a NodePattern,
        extra_where: Vec<&'a Expr>,
    },
}

impl<'a> InnerNodeFilter<'a> {
    fn prepare(ctx: ExecCtx<'a>, node: &InnerNode<'a>) -> Self {
        let filter = Self::compile(ctx, node);
        #[cfg(test)]
        note_qpp_plan(filter.kind());
        filter
    }

    fn compile(ctx: ExecCtx<'a>, node: &InnerNode<'a>) -> Self {
        let np = node.pattern;
        let fallback = || Self::Fallback {
            pattern: np,
            extra_where: node.extra_where.clone(),
        };
        if !np.labels_serve_by_name() {
            return fallback();
        }
        let map_entries: Vec<(NamedToken, &Expr)> = match &np.properties {
            None => Vec::new(),
            Some(Expr::Map(entries)) => {
                let mut out = Vec::with_capacity(entries.len());
                for (key, value) in entries {
                    if !bound_is_row_invariant(value) {
                        return fallback();
                    }
                    out.push((pattern_prop_key(&np.prop_keys, key), value));
                }
                out
            }
            Some(_) => return fallback(),
        };
        let labels = InternedLabels::resolve(ctx, np);
        if np.where_clause.is_none() && node.extra_where.is_empty() && map_entries.is_empty() {
            return Self::Labels(labels);
        }
        match NodeBytecode::compile_entries_and_exprs(
            np.variable.as_ref(),
            map_entries,
            np.where_clause
                .as_ref()
                .into_iter()
                .chain(node.extra_where.iter().copied()),
        ) {
            Some(code) => Self::Bytecode {
                labels,
                code,
                prepared: Box::default(),
            },
            None => fallback(),
        }
    }

    #[cfg(test)]
    fn kind(&self) -> InnerPlanKind {
        match self {
            Self::Labels(_) => InnerPlanKind::LabelsOnly,
            Self::Bytecode { .. } => InnerPlanKind::Bytecode,
            Self::Fallback { .. } => InnerPlanKind::Fallback,
        }
    }

    fn admits(&self, ctx: ExecCtx<'_>, id: NodeId, row: &Row) -> Result<bool> {
        match self {
            Self::Labels(labels) => Ok(labels.admits(ctx.graph, id)),
            Self::Bytecode {
                labels,
                code,
                prepared,
            } => {
                if !labels.admits(ctx.graph, id) {
                    return Ok(false);
                }
                let prepared = match prepared.get() {
                    Some(prepared) => prepared,
                    None => {
                        let fresh = code.clone().prepare_owned(ctx)?;
                        prepared.get_or_init(|| RefCell::new(fresh))
                    }
                };
                prepared.borrow_mut().admits(ctx, id)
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
    fn prepare(ctx: ExecCtx<'a>, inner: &QppInner<'a>) -> Self {
        Self {
            head: InnerNodeFilter::prepare(ctx, &inner.head),
            tail: InnerNodeFilter::prepare(ctx, &inner.tail),
        }
    }

    pub(super) fn admits_head(&self, ctx: ExecCtx<'_>, id: NodeId, row: &Row) -> Result<bool> {
        self.head.admits(ctx, id, row)
    }

    pub(super) fn admits_tail(&self, ctx: ExecCtx<'_>, id: NodeId, row: &Row) -> Result<bool> {
        self.tail.admits(ctx, id, row)
    }

    /// Whether `head_at` passes the head filter and `tail_at` the tail filter.
    pub(super) fn admits_endpoints(
        &self,
        ctx: ExecCtx<'_>,
        head_at: NodeId,
        tail_at: NodeId,
        row: &Row,
    ) -> Result<bool> {
        Ok(self.admits_head(ctx, head_at, row)? && self.admits_tail(ctx, tail_at, row)?)
    }

    pub(super) fn admits_interior(&self, ctx: ExecCtx<'_>, id: NodeId, row: &Row) -> Result<bool> {
        self.admits_endpoints(ctx, id, id, row)
    }
}

/// A 1-hop QPP's search-side admissions, prepared once per route: the
/// boundary node filters shared with the endpoint checks, the memoised
/// interior admission (head and tail both hold at an interior node,
/// row-invariant when both endpoint filters are), and the step admission
/// of its route-constant and cross-element conjuncts.
pub(super) struct PreparedQpp<'a> {
    pub(super) filters: Rc<QppFilters<'a>>,
    pub(super) interior: InteriorAdmission<'a>,
    pub(super) step: Option<StepAdmission<'a>>,
}

/// Prepare `inner`'s admissions against `row`.
pub(super) fn prepare<'a>(
    ctx: ExecCtx<'a>,
    inner: &QppInner<'a>,
    row: &'a Row,
    caches: &RouteCaches,
) -> PreparedQpp<'a> {
    let filters = Rc::new(QppFilters::prepare(ctx, inner));
    let interior = {
        let filters = Rc::clone(&filters);
        InteriorAdmission::new(
            memoised_verdicts(move |id: NodeId| filters.admits_interior(ctx, id, row)),
            inner.head.row_invariant() && inner.tail.row_invariant(),
            caches.next_admission_id(),
        )
    };
    let step = prepare_step(ctx, inner, row, caches, &interior, Rc::clone(&filters));
    PreparedQpp {
        filters,
        interior,
        step,
    }
}

/// The step admission of a 1-hop QPP's route-constant and cross-element
/// group `WHERE` conjuncts, `None` when it has neither.
fn prepare_step<'a>(
    ctx: ExecCtx<'a>,
    inner: &QppInner<'a>,
    row: &'a Row,
    caches: &RouteCaches,
    interior: &InteriorAdmission<'a>,
    filters: Rc<QppFilters<'a>>,
) -> Option<StepAdmission<'a>> {
    if inner.const_conjuncts.is_empty() && inner.step_conjuncts.is_empty() {
        return None;
    }
    let row_invariant = step_row_invariant(inner) && interior.row_invariant();
    let memoise = !inner.step_conjuncts.is_empty();
    let check = step_check(ctx, inner, row, filters);
    let check: AdmissionCheck<'a, Step> = if memoise {
        memoised_verdicts(check)
    } else {
        Rc::new(check)
    };
    Some(StepAdmission::new(
        check,
        row_invariant,
        caches.next_admission_id(),
    ))
}

/// Whether the step conjuncts read only the QPP's own elements and every
/// conjunct is row-stable.
fn step_row_invariant(inner: &QppInner<'_>) -> bool {
    inner
        .const_conjuncts
        .iter()
        .all(|expr| bound_is_row_invariant(expr))
        && inner.step_conjuncts.iter().all(|expr| {
            let mut vars = HashSet::new();
            expr_vars(expr, &mut vars);
            crate::eval::row_stable(expr)
                && vars_read_only_matching(&vars, |name| inner.vars.elem_of(name).is_some())
        })
}

fn step_check<'a>(
    ctx: ExecCtx<'a>,
    inner: &QppInner<'a>,
    row: &'a Row,
    filters: Rc<QppFilters<'a>>,
) -> impl Fn(Step) -> Result<bool> + 'a {
    let vars = inner.vars;
    let const_conjuncts = inner.const_conjuncts.clone();
    let step_conjuncts = inner.step_conjuncts.clone();
    let const_verdict = OnceCell::new();
    move |Step { from, rid, to }| {
        if !filters.admits_endpoints(ctx, from, to, row)?
            || !eval_consts(ctx, row, &const_conjuncts, &const_verdict)?
        {
            return Ok(false);
        }
        if step_conjuncts.is_empty() {
            return Ok(true);
        }
        let mut probe = row.clone();
        if let Some(name) = vars.head {
            probe.insert(name.to_string(), bind_node_stub(ctx.graph, from));
        }
        if let Some(name) = vars.rel {
            probe.insert(name.to_string(), bind_rel_stub(ctx.graph, rid));
        }
        if let Some(name) = vars.tail {
            probe.insert(name.to_string(), bind_node_stub(ctx.graph, to));
        }
        for expr in &step_conjuncts {
            if !predicate_holds(ctx.graph, &probe, expr, ctx.params)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

fn eval_consts(
    ctx: ExecCtx<'_>,
    row: &Row,
    const_conjuncts: &[&Expr],
    const_verdict: &OnceCell<bool>,
) -> Result<bool> {
    if let Some(&verdict) = const_verdict.get() {
        return Ok(verdict);
    }
    let holds = conjuncts_hold(ctx.graph, row, const_conjuncts, ctx.params)?;
    let filled = const_verdict.set(holds).is_ok();
    debug_assert!(filled, "the const verdict is filled once");
    Ok(holds)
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
/// inline `WHERE`, and the group `WHERE` conjuncts reading only this node)
/// against `id` using general tree evaluation.
fn qpp_node_ok(
    ctx: ExecCtx<'_>,
    id: NodeId,
    np: &NodePattern,
    extra_where: &[&Expr],
    row: &Row,
) -> Result<bool> {
    if np.where_clause.is_none() && extra_where.is_empty() {
        return node_ok(ctx.graph, id, np, row, ctx.params);
    }
    let Some(probe) = gpm_bind_candidate_row(ctx.graph, ctx.params, np, id, row)? else {
        return Ok(false);
    };
    for expr in np
        .where_clause
        .as_ref()
        .into_iter()
        .chain(extra_where.iter().copied())
    {
        if !predicate_holds(ctx.graph, &probe, expr, ctx.params)? {
            return Ok(false);
        }
    }
    Ok(true)
}
