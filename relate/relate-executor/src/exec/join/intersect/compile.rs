//! The compile phase of the WCOJ `Intersect` operator (ADR-0749): the
//! [`CompiledWcoj`] program — per-vertex filters, resolved back edges
//! and self loops, the interned type table, the edge uniqueness
//! groups — built from the planner's `WcojPlan`. The walker that
//! executes the program and the entry points live in the sibling
//! `mod.rs`; `wcoj_entry` (the per-clause-group fusion, ADR-0799)
//! reaches the program through the module's re-export.

use relate_core::{NodeId, Result};
use relate_ir::{pattern_prop_key, var_prop_named, BinaryOp, Direction, Expr, PathPattern};
use relate_names::{NamedToken, SmallName, Token};
use relate_planner::WcojPlan;

use crate::ctx::ExecCtx;
use crate::eval::bytecode::{NodeBytecode, PreparedBytecode};
use crate::exec::kernels::program::InternedLabels;
use crate::exec::pushdown::flatten_and_owned;
use crate::graph::NodeReadGuard;

use super::super::csr_intersect::TypeTable;

/// Immutable per-vertex static label checks and compiled `NodeBytecode`.
/// Prepared per-worker bytecode scratch lives in [`WcojState::prepared_bytecodes`]
/// so one [`CompiledWcoj`] is shared (`Sync`) across all parallel workers.
pub(super) struct VertexFilter<'a> {
    labels: Vec<InternedLabels<'a>>,
    bytecode: Option<NodeBytecode>,
}

impl VertexFilter<'_> {
    pub(super) fn admits(
        &self,
        ctx: ExecCtx<'_>,
        prepared: Option<&mut PreparedBytecode<'_>>,
        node: NodeId,
    ) -> Result<bool> {
        for lbl in &self.labels {
            if !lbl.admits(ctx.graph, node) {
                return Ok(false);
            }
        }
        if let Some(bc) = prepared {
            return bc.admits(ctx, node);
        }
        debug_assert!(
            self.bytecode.is_none(),
            "prepared bytecode missing for level with compiled NodeBytecode"
        );
        Ok(true)
    }

    #[inline]
    pub(super) fn admits_labels_with_guard(
        &self,
        nodes: &NodeReadGuard<'_>,
        ts: u64,
        node: NodeId,
    ) -> bool {
        for lbl in &self.labels {
            if !lbl.admits_with_guard(nodes, ts, node) {
                return false;
            }
        }
        true
    }
}

pub(in crate::exec::join) struct ResolvedBackEdge {
    pub(super) from_level: usize,
    pub(in crate::exec::join) dir: Direction,
    pub(in crate::exec::join) type_slot: u16,
}

pub(in crate::exec::join) struct ResolvedSelfLoop {
    pub(super) dir: Direction,
    pub(super) type_slot: u16,
}

/// One side of a cross-vertex comparison predicate pushed into a WCOJ level.
#[derive(Clone)]
pub(super) enum CrossOperand {
    /// `<var>.<prop>` — resolved property read.
    Prop(NamedToken),
    /// `id(<var>)` — internal node id (`Value::Int(node_id)`).
    Id,
    /// `<var>` — node identity (`=` / `<>` only).
    Node,
}

impl CrossOperand {
    fn is_prop(&self) -> bool {
        matches!(self, Self::Prop(_))
    }

    fn prop_guard_ready(&self) -> bool {
        match self {
            Self::Prop((_, Token::Unresolved)) => false,
            Self::Prop((_, Token::Id(_) | Token::Absent)) | Self::Id | Self::Node => true,
        }
    }
}

/// The 6 comparison operators supported by cross-vertex WCOJ pushdown.
/// Non-comparison predicates (`IN`, `STARTS WITH`, `ENDS WITH`, `CONTAINS`,
/// `=~`) are declined at compile time to `residual_conjuncts`.
#[derive(Clone, Copy)]
pub(super) enum CrossCmpOp {
    Eq,
    Neq,
    Lt,
    Lte,
    Gt,
    Gte,
}

impl CrossCmpOp {
    fn from_binary(op: BinaryOp) -> Option<Self> {
        match op {
            BinaryOp::Eq => Some(Self::Eq),
            BinaryOp::Neq => Some(Self::Neq),
            BinaryOp::Lt => Some(Self::Lt),
            BinaryOp::Lte => Some(Self::Lte),
            BinaryOp::Gt => Some(Self::Gt),
            BinaryOp::Gte => Some(Self::Gte),
            _ => None,
        }
    }

    fn flip(self) -> Self {
        match self {
            Self::Eq => Self::Eq,
            Self::Neq => Self::Neq,
            Self::Lt => Self::Gt,
            Self::Lte => Self::Gte,
            Self::Gt => Self::Lt,
            Self::Gte => Self::Lte,
        }
    }

    pub(super) fn as_binary(self) -> BinaryOp {
        match self {
            Self::Eq => BinaryOp::Eq,
            Self::Neq => BinaryOp::Neq,
            Self::Lt => BinaryOp::Lt,
            Self::Lte => BinaryOp::Lte,
            Self::Gt => BinaryOp::Gt,
            Self::Gte => BinaryOp::Gte,
        }
    }
}

/// Binary comparison between an already-bound outer vertex (`outer_level < level`)
/// and the candidate vertex at `level`, normalized so `outer` is on the LHS and
/// `inner` is on the RHS (`outer <op> inner`).
pub(super) struct CrossLevelPred {
    pub(super) outer_level: usize,
    pub(super) outer: CrossOperand,
    pub(super) op: CrossCmpOp,
    pub(super) inner: CrossOperand,
}

fn parse_cross_operand(expr: &Expr, plan: &WcojPlan) -> Option<(usize, CrossOperand)> {
    let find_level = |var: &SmallName| {
        plan.vertices
            .iter()
            .position(|v| v.variable.as_ref() == Some(var))
    };
    if let Some((var, key)) = var_prop_named(expr) {
        return find_level(var).map(|lvl| (lvl, CrossOperand::Prop(key)));
    }
    if let Expr::Function {
        name,
        distinct: false,
        args,
    } = expr
    {
        if *name == "id" {
            if let [Expr::Variable(var)] = args.as_slice() {
                return find_level(var).map(|lvl| (lvl, CrossOperand::Id));
            }
        }
    }
    if let Expr::Variable(var) = expr {
        return find_level(var).map(|lvl| (lvl, CrossOperand::Node));
    }
    None
}

/// Compile a 2-vertex comparison conjunct (`a.id < b.id`, `id(a) < id(b)`,
/// `a <> b`, etc.) into `(inner_level, CrossLevelPred)` so it prunes at the
/// earliest WCOJ level where both vertices are bound.
fn compile_cross_pred(expr: &Expr, plan: &WcojPlan) -> Option<(usize, CrossLevelPred)> {
    let Expr::Binary { op, left, right } = expr else {
        return None;
    };
    let cmp_op = CrossCmpOp::from_binary(*op)?;
    let (l_lvl, l_op) = parse_cross_operand(left, plan)?;
    let (r_lvl, r_op) = parse_cross_operand(right, plan)?;
    if l_lvl == r_lvl {
        return None;
    }
    // Node-vs-node comparisons only admit identity (`=` / `<>`); ordering on
    // nodes evaluates to null in Cypher. Mixing Node with Prop/Id declines to
    // residual_ok for exact 3VL semantics.
    match (&l_op, &r_op) {
        (CrossOperand::Node, CrossOperand::Node) => {
            if !matches!(cmp_op, CrossCmpOp::Eq | CrossCmpOp::Neq) {
                return None;
            }
        }
        (CrossOperand::Node, _) | (_, CrossOperand::Node) => return None,
        _ => {}
    }
    if l_lvl < r_lvl {
        Some((
            r_lvl,
            CrossLevelPred {
                outer_level: l_lvl,
                outer: l_op,
                op: cmp_op,
                inner: r_op,
            },
        ))
    } else {
        Some((
            l_lvl,
            CrossLevelPred {
                outer_level: r_lvl,
                outer: r_op,
                op: cmp_op.flip(),
                inner: l_op,
            },
        ))
    }
}

pub(in crate::exec::join) struct LevelSpec<'a> {
    pub(super) variable: Option<SmallName>,
    pub(super) filter: VertexFilter<'a>,
    /// Cross-vertex comparison predicates whose inner vertex is this level
    /// (`outer_level < level`), evaluated immediately on candidate admission
    /// before descending or materializing rows.
    pub(super) cross_preds: Vec<CrossLevelPred>,
    pub(in crate::exec::join) back_edges: Vec<ResolvedBackEdge>,
    pub(super) self_loops: Vec<ResolvedSelfLoop>,
    /// Precomputed edge slots in `[back_edges..., self_loops...]` order.
    pub(super) edge_slots: Vec<usize>,
    /// Precomputed uniqueness groups matching `edge_slots` order.
    pub(super) run_groups: Vec<Option<u16>>,
}

/// Compiled WCOJ program ready for either counting or row-emitting execution.
pub(in crate::exec::join) struct CompiledWcoj<'a> {
    pub(in crate::exec::join) levels: Vec<LevelSpec<'a>>,
    pub(in crate::exec::join) types: TypeTable,
    pub(in crate::exec::join) edge_vars: Vec<Option<SmallName>>,
    pub(in crate::exec::join) edge_groups: Vec<Option<u16>>,
    pub(in crate::exec::join) start_occ: (usize, usize),
    pub(in crate::exec::join) all_conjuncts: Vec<Expr>,
    pub(in crate::exec::join) residual_conjuncts: Vec<Expr>,
}

impl<'a> CompiledWcoj<'a> {
    /// Prepare per-worker mutable bytecode scratch for levels that carry a
    /// `NodeBytecode` filter. Returns an empty `Vec` (zero allocations) when
    /// no level carries bytecode.
    pub(in crate::exec::join) fn prepare_bytecodes(
        &self,
        ctx: ExecCtx<'_>,
    ) -> Result<Vec<Option<PreparedBytecode<'_>>>> {
        if self.levels.iter().all(|l| l.filter.bytecode.is_none()) {
            return Ok(Vec::new());
        }
        self.levels
            .iter()
            .map(|l| {
                l.filter
                    .bytecode
                    .as_ref()
                    .map(|bc| bc.prepare(ctx))
                    .transpose()
            })
            .collect()
    }

    /// Whether this WCOJ program evaluates only static label checks and
    /// guard-ready cross-vertex comparisons (no `PreparedBytecode` property
    /// filters and no residual `WHERE` conjuncts), allowing per-morsel
    /// `(AdjReadGuards, RelReadGuard, NodeReadGuard)` batching in counting
    /// mode with zero risk of lock re-entry.
    #[inline]
    pub(super) fn can_use_morsel_guards(&self) -> bool {
        self.levels.iter().all(|l| {
            l.filter.bytecode.is_none()
                && l.cross_preds
                    .iter()
                    .all(|p| p.outer.prop_guard_ready() && p.inner.prop_guard_ready())
        }) && self.residual_conjuncts.is_empty()
    }

    /// Whether any pushed cross-vertex predicate reads a node property (which
    /// requires `Graph::serving_store(ts).is_none()` to read directly from
    /// `NodeReadGuard`).
    #[inline]
    pub(super) fn has_cross_prop_preds(&self) -> bool {
        self.levels.iter().any(|l| {
            l.cross_preds
                .iter()
                .any(|p| p.outer.is_prop() || p.inner.is_prop())
        })
    }

    pub(in crate::exec::join) fn compile(
        ctx: ExecCtx<'_>,
        patterns: &[&'a PathPattern],
        where_clauses: &[&Expr],
        plan: &WcojPlan,
    ) -> Result<Option<Self>> {
        let mut all_conjuncts: Vec<Expr> = Vec::new();
        for &w in where_clauses {
            all_conjuncts.extend(flatten_and_owned(w));
        }

        // Partition clause WHERE conjuncts into single-vertex vs
        // multi-variable residual — the scope-aware policy: the clause's
        // VALUE scope decides which names are constants
        // ([`ValueScope::sole_pattern_var`]), so a conjunct naming a
        // constant beside its one pattern variable is still
        // single-vertex, never a second hand-rolled `expr_vars` count
        // that would treat the constant as a pattern variable.
        let mut single_var_conjuncts: Vec<Vec<&Expr>> = vec![Vec::new(); plan.vertices.len()];
        let mut level_cross_preds: Vec<Vec<CrossLevelPred>> =
            (0..plan.vertices.len()).map(|_| Vec::new()).collect();
        let mut residual_conjuncts: Vec<Expr> = Vec::new();
        let scope = ctx.value_scope();

        for c in &all_conjuncts {
            if let Some(lvl) = scope.sole_pattern_var(c).and_then(|var| {
                plan.vertices
                    .iter()
                    .position(|v| v.variable.as_ref() == Some(&var))
            }) {
                single_var_conjuncts[lvl].push(c);
                continue;
            }
            if let Some((inner_lvl, pred)) = compile_cross_pred(c, plan) {
                level_cross_preds[inner_lvl].push(pred);
                continue;
            }
            residual_conjuncts.push(c.clone());
        }

        let mut types = TypeTable::new();
        let mut edge_vars: Vec<Option<SmallName>> = Vec::with_capacity(plan.edge_count);
        let mut edge_groups: Vec<Option<u16>> = Vec::with_capacity(plan.edge_count);
        let mut levels: Vec<LevelSpec<'a>> = Vec::with_capacity(plan.vertices.len());

        for (lvl, vp) in plan.vertices.iter().enumerate() {
            let mut labels: Vec<InternedLabels<'a>> = Vec::new();
            let mut prop_entries: Vec<(NamedToken, &Expr)> = Vec::new();
            let mut inline_where: Vec<&Expr> = Vec::new();

            for &(pi, ni) in &vp.occurrences {
                let np = &patterns[pi].nodes[ni];
                if !np.labels.is_empty() {
                    // A mixed base's retained list keys a superset the
                    // interned requirement would over-answer, so
                    // `InternedLabels::resolve` declines it and the
                    // compile declines with it — the operator ladder
                    // falls to another strategy, never a wrong answer.
                    match InternedLabels::resolve(ctx, np) {
                        Some(interned) => labels.push(interned),
                        None => return Ok(None),
                    }
                }
                if let Some(props_expr) = &np.properties {
                    match props_expr {
                        Expr::Map(entries) => {
                            for (k, v) in entries {
                                prop_entries.push((pattern_prop_key(&np.prop_keys, k), v));
                            }
                        }
                        _ => return Ok(None),
                    }
                }
                if let Some(w) = &np.where_clause {
                    inline_where.push(w);
                }
            }

            // Compile property entries + single-vertex WHERE predicates via NodeBytecode.
            let mut compiled_exprs: Vec<&Expr> = Vec::new();
            for &expr in inline_where.iter().chain(single_var_conjuncts[lvl].iter()) {
                if NodeBytecode::compile_entries_and_exprs_in_scope(
                    vp.variable.as_ref(),
                    std::iter::empty(),
                    std::iter::once(expr),
                    scope,
                )
                .is_some()
                {
                    compiled_exprs.push(expr);
                } else {
                    residual_conjuncts.push(expr.clone());
                }
            }

            let bytecode = if !prop_entries.is_empty() || !compiled_exprs.is_empty() {
                let Some(code) = NodeBytecode::compile_entries_and_exprs_in_scope(
                    vp.variable.as_ref(),
                    prop_entries.iter().cloned(),
                    compiled_exprs.iter().copied(),
                    scope,
                ) else {
                    return Ok(None);
                };
                Some(code)
            } else {
                None
            };

            let total_lvl_edges = vp.backward_edges.len() + vp.self_loops.len();
            let mut edge_slots = Vec::with_capacity(total_lvl_edges);
            let mut run_groups = Vec::with_capacity(total_lvl_edges);

            let mut back_edges = Vec::with_capacity(vp.backward_edges.len());
            for be in &vp.backward_edges {
                let rp = &patterns[be.edge.pat_idx].rels[be.edge.rel_idx];
                let type_slot = types.intern(ctx.graph, rp)?;
                let edge_slot = edge_vars.len();
                edge_vars.push(be.edge.variable.clone());
                edge_groups.push(be.edge.uniqueness_group);
                edge_slots.push(edge_slot);
                run_groups.push(be.edge.uniqueness_group);
                back_edges.push(ResolvedBackEdge {
                    from_level: be.from_level,
                    dir: be.dir_from_bound,
                    type_slot,
                });
            }

            let mut self_loops = Vec::with_capacity(vp.self_loops.len());
            for sl in &vp.self_loops {
                let rp = &patterns[sl.pat_idx].rels[sl.rel_idx];
                let type_slot = types.intern(ctx.graph, rp)?;
                let edge_slot = edge_vars.len();
                edge_vars.push(sl.variable.clone());
                edge_groups.push(sl.uniqueness_group);
                edge_slots.push(edge_slot);
                run_groups.push(sl.uniqueness_group);
                self_loops.push(ResolvedSelfLoop {
                    dir: rp.direction,
                    type_slot,
                });
            }

            levels.push(LevelSpec {
                variable: vp.variable.clone(),
                filter: VertexFilter { labels, bytecode },
                cross_preds: std::mem::take(&mut level_cross_preds[lvl]),
                back_edges,
                self_loops,
                edge_slots,
                run_groups,
            });
        }

        // A plan with no vertex is one this compile cannot express — the
        // function's one decline form, never an unchecked index beside it.
        let Some(first) = plan.vertices.first() else {
            return Ok(None);
        };
        let start_occ = *first
            .occurrences
            .iter()
            .max_by_key(|&&(pi, ni)| {
                let np = &patterns[pi].nodes[ni];
                (np.properties.is_some(), np.labels.len())
            })
            .expect("a WCOJ vertex has at least one occurrence");

        Ok(Some(Self {
            levels,
            types,
            edge_vars,
            edge_groups,
            start_occ,
            all_conjuncts,
            residual_conjuncts,
        }))
    }
}
