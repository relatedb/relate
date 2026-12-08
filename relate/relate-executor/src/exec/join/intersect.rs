//! Composable Worst-Case Optimal Join (WCOJ) multi-way sorted CSR `Intersect`
//! operator for cyclic fixed-length patterns (ADR-0749).
//!
//! When closing a vertex with `k >= 2` already-bound neighbors, lazily loads
//! and caches `(peer, rid)` sorted adjacency slices via [`CsrCache`], orders
//! the `k` lists by degree ascending, and streams galloping intersection from
//! the smallest list at every level. Handles parallel edges, self-loops,
//! `DifferentRelationships` vs `RepeatableElements`, `NodeBytecode` filters,
//! write overlays, counting mode (`count(*)` / `count(v)` without row
//! allocation), and push-streaming row emission (`MatchTail`, `MatchCap`,
//! `RowFold`).

use std::collections::HashSet;
use std::ops::ControlFlow;

use relate_core::{NodeId, RelId, Result};
use relate_ir::{pattern_prop_key, Direction, Expr, PathPattern};
use relate_names::{NamedToken, SmallName};
use relate_planner::WcojPlan;

use crate::ctx::ExecCtx;
use crate::eval::bytecode::{NodeBytecode, PreparedBytecode};
use crate::exec::kernels::program::InternedLabels;
use crate::exec::pattern_policies::MatchTail;
use crate::exec::pushdown::{flatten_and_owned, residual_ok, MatchCap, Residual};
use crate::graph::{AdjReadGuards, MorselReadGuards, NodeReadGuard, PeerHop, RelReadGuard};
use crate::pattern_walk::{bind_node_stub, bind_rel_stub, node_candidates};
use crate::row::Row;
use crate::UsedSet;

use super::csr_intersect::{
    count_valid_rel_tuples, intersect_k_slices, peer_run, CsrCache, LoadedSlice, TypeTable,
};

#[cfg(test)]
thread_local! {
    pub(crate) static WCOJ_DISABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(crate) static WCOJ_ENGAGED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Test helper: run `f` with WCOJ intersect disabled, restoring the flag afterwards.
#[cfg(test)]
pub(crate) fn with_wcoj_disabled<R>(f: impl FnOnce() -> R) -> R {
    crate::exec::test_support::with_flag_disabled(&WCOJ_DISABLED, f)
}

/// Test helper: drain the WCOJ engagement counter.
#[cfg(test)]
pub(crate) fn take_wcoj_engagements() -> u32 {
    WCOJ_ENGAGED.with(|c| c.replace(0))
}

pub(crate) fn wcoj_disabled() -> bool {
    #[cfg(test)]
    {
        WCOJ_DISABLED.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        false
    }
}

pub(super) fn note_wcoj_engaged() {
    #[cfg(test)]
    WCOJ_ENGAGED.with(|c| c.set(c.get() + 1));
}

/// Prepared per-vertex static label checks and compiled `NodeBytecode`.
struct VertexFilter<'a> {
    labels: Vec<InternedLabels<'a>>,
    bytecode: Option<PreparedBytecode<'static>>,
}

impl VertexFilter<'_> {
    fn admits(&mut self, ctx: ExecCtx<'_>, node: NodeId) -> Result<bool> {
        for lbl in &self.labels {
            if !lbl.admits(ctx.graph, node) {
                return Ok(false);
            }
        }
        if let Some(bc) = &mut self.bytecode {
            return bc.admits(ctx, node);
        }
        Ok(true)
    }

    #[inline]
    fn admits_labels_with_guard(&self, nodes: &NodeReadGuard<'_>, ts: u64, node: NodeId) -> bool {
        for lbl in &self.labels {
            if !lbl.admits_with_guard(nodes, ts, node) {
                return false;
            }
        }
        true
    }
}

pub(super) struct ResolvedBackEdge {
    pub(super) from_level: usize,
    pub(super) dir: Direction,
    pub(super) type_slot: u16,
}

pub(super) struct ResolvedSelfLoop {
    pub(super) dir: Direction,
    pub(super) type_slot: u16,
}

pub(super) struct LevelSpec<'a> {
    pub(super) variable: Option<SmallName>,
    filter: VertexFilter<'a>,
    pub(super) back_edges: Vec<ResolvedBackEdge>,
    pub(super) self_loops: Vec<ResolvedSelfLoop>,
    /// Precomputed edge slots in `[back_edges..., self_loops...]` order.
    edge_slots: Vec<usize>,
    /// Precomputed uniqueness groups matching `edge_slots` order.
    run_groups: Vec<Option<u16>>,
}

/// Compiled WCOJ program ready for either counting or row-emitting execution.
pub(super) struct CompiledWcoj<'a> {
    pub(super) levels: Vec<LevelSpec<'a>>,
    pub(super) types: TypeTable,
    pub(super) edge_vars: Vec<Option<SmallName>>,
    pub(super) edge_groups: Vec<Option<u16>>,
    pub(super) start_occ: (usize, usize),
    pub(super) all_conjuncts: Vec<Expr>,
    pub(super) residual_conjuncts: Vec<Expr>,
}

impl<'a> CompiledWcoj<'a> {
    /// Whether this WCOJ program evaluates only static label checks (no
    /// `PreparedBytecode` property filters and no residual `WHERE` conjuncts),
    /// allowing per-morsel `(AdjReadGuards, RelReadGuard, NodeReadGuard)`
    /// batching in counting mode with zero risk of lock re-entry.
    #[inline]
    fn is_label_only(&self) -> bool {
        self.levels.iter().all(|l| l.filter.bytecode.is_none())
            && self.residual_conjuncts.is_empty()
    }

    pub(super) fn compile(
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
                    labels.push(InternedLabels::resolve(ctx, np));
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
                Some(code.prepare_owned(ctx)?)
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
                back_edges,
                self_loops,
                edge_slots,
                run_groups,
            });
        }

        let start_occ = *plan.vertices[0]
            .occurrences
            .iter()
            .max_by_key(|&&(pi, ni)| {
                let np = &patterns[pi].nodes[ni];
                (np.properties.is_some() as usize, np.labels.len())
            })
            .expect("vertex has at least one occurrence");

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

pub(super) enum WcojSink<'a, 'c, 'cap> {
    Count {
        total: &'c mut u128,
    },
    Rows {
        entering: &'a Row,
        tail: MatchTail<'a>,
        cap: Option<&'c mut MatchCap<'cap>>,
        on_row: &'c mut dyn FnMut(Row) -> Result<ControlFlow<()>>,
    },
}

pub(super) struct WcojState<'a, 'c, 'cap> {
    pub(super) ctx: ExecCtx<'a>,
    pub(super) program: CompiledWcoj<'a>,
    pub(super) cache: CsrCache,
    pub(super) seen_scratch: UsedSet,
    pub(super) bound_nodes: Vec<NodeId>,
    pub(super) bound_rels: Vec<RelId>,
    pub(super) used_rels: Vec<(u16, RelId)>,
    pub(super) residual_scope: HashSet<String>,
    pub(super) sink: WcojSink<'a, 'c, 'cap>,
}

/// Read-access mode for one WCOJ chunk traversal.
///
/// `Guarded` is only constructible via [`WcojReadAccess::for_chunk`], which
/// checks both `program.is_label_only()` (no bytecode or residual store locks)
/// and `graph.has_no_pending_writes()` once at chunk entry.
pub(super) enum WcojReadAccess<'g> {
    Guarded(MorselReadGuards<'g>),
    Owned,
}

impl<'g> WcojReadAccess<'g> {
    pub(super) fn for_chunk(
        graph: &'g crate::overlay::ExecGraph<'_>,
        program: &CompiledWcoj<'_>,
    ) -> Self {
        if program.is_label_only() && graph.has_no_pending_writes() {
            Self::Guarded(graph.base().morsel_read_guards())
        } else {
            Self::Owned
        }
    }
}

impl WcojState<'_, '_, '_> {
    pub(super) fn run(&mut self, patterns: &[&PathPattern]) -> Result<()> {
        let (pi, ni) = self.program.start_occ;
        let seed = self.ctx.scope_seed();
        let candidates = node_candidates(
            self.ctx.graph,
            &patterns[pi].nodes[ni],
            seed,
            self.ctx.params,
            &self.program.all_conjuncts,
        )?;
        self.run_chunk(&candidates, WcojReadAccess::Owned)
    }

    pub(super) fn run_chunk(
        &mut self,
        candidates: &[NodeId],
        access: WcojReadAccess<'_>,
    ) -> Result<()> {
        let mut walk = WcojWalk {
            state: self,
            access,
        };
        walk.run_candidates(candidates)
    }
}

struct WcojWalk<'s, 'a, 'c, 'cap, 'g> {
    state: &'s mut WcojState<'a, 'c, 'cap>,
    access: WcojReadAccess<'g>,
}

impl WcojWalk<'_, '_, '_, '_, '_> {
    #[inline]
    fn admit(&mut self, level: usize, cand: NodeId, ts: u64) -> Result<bool> {
        match &self.access {
            WcojReadAccess::Guarded(g) => Ok(self.state.program.levels[level]
                .filter
                .admits_labels_with_guard(&g.nodes, ts, cand)),
            WcojReadAccess::Owned => self.state.program.levels[level]
                .filter
                .admits(self.state.ctx, cand),
        }
    }

    /// Resolve `(AdjReadGuards, RelReadGuard)` for CSR slice loading: reuse
    /// held chunk guards when in `Guarded` mode, else acquire short-lived base
    /// guards on clean read snapshots, else fall back to overlay reads (`None`).
    fn with_adj_rel_guards<R>(
        &mut self,
        f: impl FnOnce(&mut WcojState<'_, '_, '_>, Option<(&AdjReadGuards<'_>, &RelReadGuard<'_>)>) -> R,
    ) -> R {
        match &self.access {
            WcojReadAccess::Guarded(g) => f(self.state, Some((&g.adj, &g.rels))),
            WcojReadAccess::Owned => {
                if self.state.ctx.graph.has_no_pending_writes() {
                    let base = self.state.ctx.graph.base();
                    let adj = base.adj_read_guards();
                    let rels = base.rels_read_guard();
                    f(self.state, Some((&adj, &rels)))
                } else {
                    f(self.state, None)
                }
            }
        }
    }

    fn run_candidates(&mut self, candidates: &[NodeId]) -> Result<()> {
        let ts = self.state.ctx.graph.snapshot_ts();
        for &cand in candidates {
            self.state.ctx.graph.cancel_tick()?;
            if !self.admit(0, cand, ts)? {
                continue;
            }
            self.state.bound_nodes[0] = cand;
            if self.enter_with_self_loops(0, cand, &[])?.is_break() {
                break;
            }
        }
        Ok(())
    }

    fn load_single_slice(
        &mut self,
        from_node: NodeId,
        dir: Direction,
        type_slot: u16,
    ) -> Result<LoadedSlice> {
        if let Some(hit) = self.state.cache.get_cached(from_node, dir, type_slot) {
            return Ok(hit);
        }
        self.with_adj_rel_guards(|state, guards| {
            let types = state.program.types.resolved(type_slot);
            match guards {
                Some((adj, rels)) => state.cache.load_with_guards(
                    state.ctx.graph,
                    adj,
                    rels,
                    from_node,
                    dir,
                    type_slot,
                    types,
                    &mut state.seen_scratch,
                ),
                None => state
                    .cache
                    .load(state.ctx.graph, from_node, dir, type_slot, types),
            }
        })
    }

    fn load_multi_slices(&mut self, level: usize) -> Result<Option<Vec<LoadedSlice>>> {
        self.with_adj_rel_guards(|state, guards| {
            let k = state.program.levels[level].back_edges.len();
            let mut load_order: Vec<(usize, usize)> = (0..k)
                .map(|bi| {
                    let be = &state.program.levels[level].back_edges[bi];
                    let from_node = state.bound_nodes[be.from_level];
                    let types = state.program.types.resolved(be.type_slot);
                    let approx = match guards {
                        Some((adj, _)) => adj.typed_adj_len(from_node, be.dir, types),
                        None => state
                            .ctx
                            .graph
                            .typed_adj_len_resolved(from_node, be.dir, types),
                    };
                    (approx, bi)
                })
                .collect();
            load_order.sort_unstable_by_key(|&(deg, _)| deg);

            let mut loaded: Vec<Option<LoadedSlice>> = (0..k).map(|_| None).collect();
            for &(_, bi) in &load_order {
                let be = &state.program.levels[level].back_edges[bi];
                let from_node = state.bound_nodes[be.from_level];
                let types = state.program.types.resolved(be.type_slot);
                let slice = match guards {
                    Some((adj, rels)) => state.cache.load_with_guards(
                        state.ctx.graph,
                        adj,
                        rels,
                        from_node,
                        be.dir,
                        be.type_slot,
                        types,
                        &mut state.seen_scratch,
                    )?,
                    None => {
                        state
                            .cache
                            .load(state.ctx.graph, from_node, be.dir, be.type_slot, types)?
                    }
                };
                if slice.is_empty() {
                    return Ok(None);
                }
                loaded[bi] = Some(slice);
            }
            Ok(Some(
                loaded.into_iter().map(|s| s.expect("loaded")).collect(),
            ))
        })
    }

    fn enter_with_self_loops(
        &mut self,
        level: usize,
        cand: NodeId,
        back_runs: &[&[PeerHop]],
    ) -> Result<ControlFlow<()>> {
        let n_self = self.state.program.levels[level].self_loops.len();
        if n_self == 0 {
            return self.assign_edges_and_descend(level, back_runs, &[]);
        }

        let mut loaded: Vec<LoadedSlice> = Vec::with_capacity(n_self);
        for si in 0..n_self {
            let sl = &self.state.program.levels[level].self_loops[si];
            let (dir, type_slot) = (sl.dir, sl.type_slot);
            let slice = self.load_single_slice(cand, dir, type_slot)?;
            if peer_run(slice.as_slice(), cand).is_empty() {
                return Ok(ControlFlow::Continue(()));
            }
            loaded.push(slice);
        }

        let sl_slices: Vec<&[PeerHop]> = loaded
            .iter()
            .map(|s| peer_run(s.as_slice(), cand))
            .collect();
        self.assign_edges_and_descend(level, back_runs, &sl_slices)
    }

    fn assign_edges_and_descend(
        &mut self,
        level: usize,
        back_runs: &[&[PeerHop]],
        self_runs: &[&[PeerHop]],
    ) -> Result<ControlFlow<()>> {
        let last_level = self.state.program.levels.len() - 1;
        if level == last_level
            && self.state.program.residual_conjuncts.is_empty()
            && matches!(self.state.sink, WcojSink::Count { .. })
        {
            let mut all_runs: Vec<&[PeerHop]> =
                Vec::with_capacity(back_runs.len() + self_runs.len());
            all_runs.extend_from_slice(back_runs);
            all_runs.extend_from_slice(self_runs);
            let mult = count_valid_rel_tuples(
                &all_runs,
                &self.state.program.levels[level].run_groups,
                &self.state.used_rels,
            );
            if let WcojSink::Count { total } = &mut self.state.sink {
                **total = total.saturating_add(mult);
            }
            return Ok(ControlFlow::Continue(()));
        }

        let mut all_runs: Vec<&[PeerHop]> = Vec::with_capacity(back_runs.len() + self_runs.len());
        all_runs.extend_from_slice(back_runs);
        all_runs.extend_from_slice(self_runs);

        self.assign_edge_rec(level, 0, &all_runs)
    }

    fn assign_edge_rec(
        &mut self,
        level: usize,
        idx: usize,
        all_runs: &[&[PeerHop]],
    ) -> Result<ControlFlow<()>> {
        if idx == all_runs.len() {
            let last_level = self.state.program.levels.len() - 1;
            return if level == last_level {
                debug_assert!(
                    matches!(self.access, WcojReadAccess::Owned),
                    "emit_leaf acquires store locks and must not run while holding MorselReadGuards"
                );
                self.state.emit_leaf()
            } else {
                self.descend_level(level + 1)
            };
        }

        let slot = self.state.program.levels[level].edge_slots[idx];
        let group = self.state.program.edge_groups[slot];
        for hop in all_runs[idx] {
            if let Some(g) = group {
                if self.state.used_rels.contains(&(g, hop.rid)) {
                    continue;
                }
                self.state.bound_rels[slot] = hop.rid;
                self.state.used_rels.push((g, hop.rid));
                let flow = self.assign_edge_rec(level, idx + 1, all_runs)?;
                self.state.used_rels.pop();
                if flow.is_break() {
                    return Ok(ControlFlow::Break(()));
                }
            } else {
                self.state.bound_rels[slot] = hop.rid;
                let flow = self.assign_edge_rec(level, idx + 1, all_runs)?;
                if flow.is_break() {
                    return Ok(ControlFlow::Break(()));
                }
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    fn descend_level(&mut self, level: usize) -> Result<ControlFlow<()>> {
        let k = self.state.program.levels[level].back_edges.len();
        debug_assert!(k >= 1);
        let ts = self.state.ctx.graph.snapshot_ts();

        if k == 1 {
            let be = &self.state.program.levels[level].back_edges[0];
            let (from_node, dir, type_slot) =
                (self.state.bound_nodes[be.from_level], be.dir, be.type_slot);
            let loaded = self.load_single_slice(from_node, dir, type_slot)?;
            if loaded.is_empty() {
                return Ok(ControlFlow::Continue(()));
            }
            let slice = loaded.as_slice();
            let mut i = 0usize;
            while i < slice.len() {
                self.state.ctx.graph.cancel_tick()?;
                let cand = slice[i].peer;
                let mut end = i + 1;
                while end < slice.len() && slice[end].peer == cand {
                    end += 1;
                }
                let run = &slice[i..end];
                i = end;

                if !self.admit(level, cand, ts)? {
                    continue;
                }
                self.state.bound_nodes[level] = cand;
                if self.enter_with_self_loops(level, cand, &[run])?.is_break() {
                    return Ok(ControlFlow::Break(()));
                }
            }
            return Ok(ControlFlow::Continue(()));
        }

        // k >= 2: order backward edges by approximate degree ascending before
        // loading so an empty neighbor short-circuits without loading hubs, then
        // stream multi-way sorted CSR galloping intersection directly.
        let Some(loaded) = self.load_multi_slices(level)? else {
            return Ok(ControlFlow::Continue(()));
        };
        let slices: Vec<&[PeerHop]> = loaded.iter().map(LoadedSlice::as_slice).collect();

        intersect_k_slices(&slices, |cand, runs| {
            self.state.ctx.graph.cancel_tick()?;
            if !self.admit(level, cand, ts)? {
                return Ok(ControlFlow::Continue(()));
            }
            self.state.bound_nodes[level] = cand;
            self.enter_with_self_loops(level, cand, runs)
        })
    }
}

impl WcojState<'_, '_, '_> {
    fn build_bound_row(&self, base: Option<&Row>) -> Row {
        let mut row = base.cloned().unwrap_or_default();
        for (lvl, spec) in self.program.levels.iter().enumerate() {
            if let Some(var) = &spec.variable {
                row.insert(
                    var.to_string(),
                    bind_node_stub(self.ctx.graph, self.bound_nodes[lvl]),
                );
            }
        }
        for (slot, var) in self.program.edge_vars.iter().enumerate() {
            if let Some(var) = var {
                row.insert(
                    var.to_string(),
                    bind_rel_stub(self.ctx.graph, self.bound_rels[slot]),
                );
            }
        }
        row
    }

    fn emit_leaf(&mut self) -> Result<ControlFlow<()>> {
        let has_residual = !self.program.residual_conjuncts.is_empty();
        let row_opt = match &self.sink {
            WcojSink::Count { .. } => has_residual.then(|| self.build_bound_row(None)),
            WcojSink::Rows { entering, .. } => Some(self.build_bound_row(Some(entering))),
        };
        if has_residual {
            let row = row_opt.as_ref().expect("built when residual present");
            let residual = Residual {
                conjuncts: &self.program.residual_conjuncts,
                scope: &self.residual_scope,
            };
            if !residual_ok(self.ctx.graph, row, self.ctx.params, &residual)? {
                return Ok(ControlFlow::Continue(()));
            }
        }
        match &mut self.sink {
            WcojSink::Count { total } => {
                **total = total.saturating_add(1);
                Ok(ControlFlow::Continue(()))
            }
            WcojSink::Rows {
                tail, cap, on_row, ..
            } => {
                let row = row_opt.expect("built for rows sink");
                if let Some(finished) = tail.finish_row(self.ctx.graph, row, cap.as_deref_mut())? {
                    if on_row(finished)?.is_break() {
                        return Ok(ControlFlow::Break(()));
                    }
                    if cap.as_ref().is_some_and(|c| c.full()) {
                        return Ok(ControlFlow::Break(()));
                    }
                }
                Ok(ControlFlow::Continue(()))
            }
        }
    }
}
