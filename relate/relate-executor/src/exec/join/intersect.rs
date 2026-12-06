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
use std::mem::size_of;
use std::ops::ControlFlow;

use relate_core::{NodeId, RelId, Result};
use relate_ir::{
    classify_aggregate, expr_vars, pattern_prop_key, AggregateKind, Clause, Direction, Expr,
    MatchMode, PathPattern, Projection,
};
use relate_names::{NamedToken, SmallName};
use relate_planner::{plan_wcoj, MatchStrategy, WcojPlan};

use crate::ctx::ExecCtx;
use crate::eval::bytecode::{NodeBytecode, PreparedBytecode};
use crate::exec::agg_fold::FoldedReturn;
use crate::exec::graph_stats::GraphStats;
use crate::exec::kernels::count_fold_tail;
use crate::exec::kernels::program::InternedLabels;
use crate::exec::match_clause::MatchClauseInputs;
use crate::exec::parallel::{run_chunks_parallel, MIN_PARALLEL_MULTI_HOP_WORK};
use crate::exec::pattern_policies::{MatchReduce, MatchTail};
use crate::exec::profiling::count_neighbor_walks;
use crate::exec::pushdown::{flatten_and_owned, match_scope, residual_ok, MatchCap, Residual};
use crate::graph::{AdjReadGuards, MorselReadGuards, NodeReadGuard, PeerHop, RelReadGuard};
use crate::pattern_walk::{bind_node_stub, bind_rel_stub, node_candidates};
use crate::row::Row;
use crate::UsedSet;

use super::csr_intersect::{
    count_valid_rel_tuples, intersect_k_slices, peer_run, CsrCache, LoadedSlice, TypeTable,
    MAX_CSR_CACHE_ENTRIES,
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

struct ResolvedBackEdge {
    from_level: usize,
    dir: Direction,
    type_slot: u16,
    edge_slot: usize,
}

struct ResolvedSelfLoop {
    dir: Direction,
    type_slot: u16,
    edge_slot: usize,
}

struct LevelSpec<'a> {
    variable: Option<SmallName>,
    filter: VertexFilter<'a>,
    back_edges: Vec<ResolvedBackEdge>,
    self_loops: Vec<ResolvedSelfLoop>,
}

/// Compiled WCOJ program ready for either counting or row-emitting execution.
struct CompiledWcoj<'a> {
    levels: Vec<LevelSpec<'a>>,
    types: TypeTable,
    edge_vars: Vec<Option<SmallName>>,
    start_occ: (usize, usize),
    all_conjuncts: Vec<Expr>,
    residual_conjuncts: Vec<Expr>,
    match_mode: MatchMode,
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

    fn compile(
        ctx: ExecCtx<'_>,
        patterns: &'a [PathPattern],
        where_clause: Option<&Expr>,
        match_mode: MatchMode,
        plan: &WcojPlan,
    ) -> Result<Option<Self>> {
        let all_conjuncts = where_clause.map(flatten_and_owned).unwrap_or_default();

        // Partition clause WHERE conjuncts into single-vertex vs multi-variable residual.
        let mut single_var_conjuncts: Vec<Vec<&Expr>> = vec![Vec::new(); plan.vertices.len()];
        let mut residual_conjuncts: Vec<Expr> = Vec::new();
        let mut vars_buf: HashSet<String> = HashSet::new();

        for c in &all_conjuncts {
            vars_buf.clear();
            expr_vars(c, &mut vars_buf);
            if vars_buf.len() == 1 {
                let only = vars_buf.iter().next().expect("len == 1");
                if let Some(lvl) = plan
                    .vertices
                    .iter()
                    .position(|v| v.variable.as_ref().is_some_and(|n| n == only.as_str()))
                {
                    single_var_conjuncts[lvl].push(c);
                    continue;
                }
            }
            residual_conjuncts.push(c.clone());
        }

        let mut types = TypeTable::new();
        let mut edge_vars: Vec<Option<SmallName>> = Vec::with_capacity(plan.edge_count);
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
                if NodeBytecode::compile_entries_and_exprs(
                    vp.variable.as_ref(),
                    std::iter::empty(),
                    std::iter::once(expr),
                )
                .is_some()
                {
                    compiled_exprs.push(expr);
                } else {
                    residual_conjuncts.push(expr.clone());
                }
            }

            let bytecode = if !prop_entries.is_empty() || !compiled_exprs.is_empty() {
                let Some(code) = NodeBytecode::compile_entries_and_exprs(
                    vp.variable.as_ref(),
                    prop_entries.iter().cloned(),
                    compiled_exprs.iter().copied(),
                ) else {
                    return Ok(None);
                };
                Some(code.prepare_owned(ctx)?)
            } else {
                None
            };

            let mut back_edges = Vec::with_capacity(vp.backward_edges.len());
            for be in &vp.backward_edges {
                let rp = &patterns[be.edge.pat_idx].rels[be.edge.rel_idx];
                let type_slot = types.intern(ctx.graph, rp)?;
                let edge_slot = edge_vars.len();
                edge_vars.push(be.edge.variable.clone());
                back_edges.push(ResolvedBackEdge {
                    from_level: be.from_level,
                    dir: be.dir_from_bound,
                    type_slot,
                    edge_slot,
                });
            }

            let mut self_loops = Vec::with_capacity(vp.self_loops.len());
            for sl in &vp.self_loops {
                let rp = &patterns[sl.pat_idx].rels[sl.rel_idx];
                let type_slot = types.intern(ctx.graph, rp)?;
                let edge_slot = edge_vars.len();
                edge_vars.push(sl.variable.clone());
                self_loops.push(ResolvedSelfLoop {
                    dir: rp.direction,
                    type_slot,
                    edge_slot,
                });
            }

            levels.push(LevelSpec {
                variable: vp.variable.clone(),
                filter: VertexFilter { labels, bytecode },
                back_edges,
                self_loops,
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
            start_occ,
            all_conjuncts,
            residual_conjuncts,
            match_mode,
        }))
    }
}

enum WcojSink<'a, 'c, 'cap> {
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

struct WcojState<'a, 'c, 'cap> {
    ctx: ExecCtx<'a>,
    program: CompiledWcoj<'a>,
    cache: CsrCache,
    seen_scratch: UsedSet,
    bound_nodes: Vec<NodeId>,
    bound_rels: Vec<RelId>,
    used_rels: Vec<RelId>,
    residual_scope: HashSet<String>,
    sink: WcojSink<'a, 'c, 'cap>,
}

/// Read-access mode for one WCOJ chunk traversal.
///
/// `Guarded` is only constructible via [`WcojReadAccess::for_chunk`], which
/// checks both `program.is_label_only()` (no bytecode or residual store locks)
/// and `graph.has_no_pending_writes()` once at chunk entry.
enum WcojReadAccess<'g> {
    Guarded(MorselReadGuards<'g>),
    Owned,
}

impl<'g> WcojReadAccess<'g> {
    fn for_chunk(graph: &'g crate::overlay::ExecGraph<'_>, program: &CompiledWcoj<'_>) -> Self {
        if program.is_label_only() && graph.has_no_pending_writes() {
            Self::Guarded(graph.base().morsel_read_guards())
        } else {
            Self::Owned
        }
    }
}

impl WcojState<'_, '_, '_> {
    fn run(&mut self, patterns: &[PathPattern]) -> Result<()> {
        let (pi, ni) = self.program.start_occ;
        let empty = Row::new();
        let candidates = node_candidates(
            self.ctx.graph,
            &patterns[pi].nodes[ni],
            &empty,
            self.ctx.params,
            &self.program.all_conjuncts,
        )?;
        self.run_chunk(&candidates, WcojReadAccess::Owned)
    }

    fn run_chunk(&mut self, candidates: &[NodeId], access: WcojReadAccess<'_>) -> Result<()> {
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
                &self.state.used_rels,
                self.state.program.match_mode,
            );
            if let WcojSink::Count { total } = &mut self.state.sink {
                **total = total.saturating_add(mult);
            }
            return Ok(ControlFlow::Continue(()));
        }

        let mut edge_slots: Vec<usize> = Vec::with_capacity(back_runs.len() + self_runs.len());
        for be in &self.state.program.levels[level].back_edges {
            edge_slots.push(be.edge_slot);
        }
        for sl in &self.state.program.levels[level].self_loops {
            edge_slots.push(sl.edge_slot);
        }

        let mut all_runs: Vec<&[PeerHop]> = Vec::with_capacity(edge_slots.len());
        all_runs.extend_from_slice(back_runs);
        all_runs.extend_from_slice(self_runs);

        self.assign_edge_rec(level, 0, &edge_slots, &all_runs)
    }

    fn assign_edge_rec(
        &mut self,
        level: usize,
        idx: usize,
        edge_slots: &[usize],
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

        let slot = edge_slots[idx];
        let enforce_unique = self.state.program.match_mode == MatchMode::DifferentRelationships;
        for hop in all_runs[idx] {
            if enforce_unique && self.state.used_rels.contains(&hop.rid) {
                continue;
            }
            self.state.bound_rels[slot] = hop.rid;
            self.state.used_rels.push(hop.rid);
            let flow = self.assign_edge_rec(level, idx + 1, edge_slots, all_runs)?;
            self.state.used_rels.pop();
            if flow.is_break() {
                return Ok(ControlFlow::Break(()));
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

fn wcoj_counted_return<'c>(
    clause: Option<&'c Clause>,
    patterns: &[PathPattern],
) -> Option<&'c Projection> {
    let Some(Clause::Return {
        distinct: false,
        group_by: None,
        items,
        order,
        skip: None,
        limit: None,
    }) = clause
    else {
        return None;
    };
    let ([item], true) = (items.as_slice(), order.is_empty()) else {
        return None;
    };
    match &item.expr {
        Expr::CountStar => Some(item),
        Expr::Function {
            name,
            distinct: false,
            args,
        } if name.with_str(classify_aggregate) == Some(AggregateKind::Count) => {
            let [Expr::Variable(var)] = args.as_slice() else {
                return None;
            };
            let is_pattern_var = patterns.iter().any(|p| {
                p.nodes.iter().any(|n| n.variable.as_ref() == Some(var))
                    || p.rels.iter().any(|r| r.variable.as_ref() == Some(var))
            });
            is_pattern_var.then_some(item)
        }
        _ => None,
    }
}

/// Execute a WCOJ count over a stream of candidate chunks, constructing one
/// [`WcojState`] and acquiring per-chunk [`WcojReadAccess`] via
/// [`WcojReadAccess::for_chunk`] (shared by both parallel workers and the
/// serial fallback).
fn run_counted_chunks<'a>(
    ctx: ExecCtx<'a>,
    program: CompiledWcoj<'a>,
    residual_scope: HashSet<String>,
    for_each_chunk: impl FnOnce(&mut dyn FnMut(&[NodeId]) -> Result<()>) -> Result<()>,
) -> Result<u128> {
    let n_verts = program.levels.len();
    let n_edges = program.edge_vars.len();
    let cache = CsrCache::new(ctx.graph)?;
    let mut total = 0u128;
    let store_reads = {
        let mut state = WcojState {
            ctx,
            program,
            cache,
            seen_scratch: UsedSet::default(),
            bound_nodes: vec![0; n_verts],
            bound_rels: vec![0; n_edges],
            used_rels: Vec::with_capacity(n_edges),
            residual_scope,
            sink: WcojSink::Count { total: &mut total },
        };
        for_each_chunk(&mut |chunk| {
            let access = WcojReadAccess::for_chunk(ctx.graph, &state.program);
            state.run_chunk(chunk, access)
        })?;
        state.cache.store_reads
    };
    count_neighbor_walks(store_reads);
    Ok(total)
}

#[inline]
fn wcoj_chunk_size(n_candidates: usize, workers: usize) -> usize {
    (n_candidates / (workers.max(1) * 8)).clamp(8, 128)
}

/// Counting-mode WCOJ entry point for `MATCH <cyclic> RETURN count(*)` / `count(v)`.
pub(crate) fn try_fold_wcoj_count(
    ctx: ExecCtx<'_>,
    rows: &[Row],
    clauses: &[Clause],
) -> Result<Option<FoldedReturn>> {
    if wcoj_disabled() {
        return Ok(None);
    }
    let [entering] = rows else {
        return Ok(None);
    };
    let Some(Clause::Match {
        optional: false,
        match_mode,
        patterns,
        where_clause,
        search: None,
        ..
    }) = clauses.first()
    else {
        return Ok(None);
    };
    let Some(item) = wcoj_counted_return(clauses.get(1), patterns) else {
        return Ok(None);
    };
    if entering.iter().next().is_some() {
        return Ok(None);
    }

    let empty_bound = HashSet::new();
    let stats = GraphStats::new(ctx.graph.base(), ctx.params);
    let Some(plan) = plan_wcoj(patterns, where_clause.as_ref(), &empty_bound, &stats) else {
        return Ok(None);
    };
    let Some(program) =
        CompiledWcoj::compile(ctx, patterns, where_clause.as_ref(), *match_mode, &plan)?
    else {
        return Ok(None);
    };

    #[cfg(test)]
    WCOJ_ENGAGED.with(|c| c.set(c.get() + 1));

    let (pi, ni) = program.start_occ;
    let empty = Row::new();
    let candidates = node_candidates(
        ctx.graph,
        &patterns[pi].nodes[ni],
        &empty,
        ctx.params,
        &program.all_conjuncts,
    )?;

    let residual_scope = match_scope(ctx.graph, entering, patterns);
    let workers = relate_core::resolve_query_threads();
    let chunk_size = wcoj_chunk_size(candidates.len(), workers);

    if candidates.len() >= MIN_PARALLEL_MULTI_HOP_WORK {
        let per_worker_bytes = (MAX_CSR_CACHE_ENTRIES * size_of::<PeerHop>() + 64 * 1024) as u64;
        if let Some(total) = run_chunks_parallel(
            ctx,
            &candidates,
            chunk_size,
            2,
            per_worker_bytes,
            0u128,
            |worker_ctx, source| {
                let _worker_charge =
                    relate_core::tokens::WorkspaceCharge::retain(per_worker_bytes)?;
                let worker_program = CompiledWcoj::compile(
                    worker_ctx,
                    patterns,
                    where_clause.as_ref(),
                    *match_mode,
                    &plan,
                )?
                .expect("WCOJ program already compiled on coordinator");
                run_counted_chunks(
                    worker_ctx,
                    worker_program,
                    residual_scope.clone(),
                    |on_chunk| source.for_each_chunk(worker_ctx.graph, on_chunk),
                )
            },
            |acc, part| {
                *acc = acc.saturating_add(part);
                Ok(())
            },
        )? {
            return Ok(count_fold_tail(ctx.graph, total, item));
        }
    }

    let total = run_counted_chunks(ctx, program, residual_scope, |on_chunk| {
        for chunk in candidates.chunks(chunk_size) {
            on_chunk(chunk)?;
        }
        Ok(())
    })?;

    Ok(count_fold_tail(ctx.graph, total, item))
}

/// Push-streaming WCOJ entry point inside `run_match_operator_ladder`.
///
/// Streams every matched and reduced row directly into `on_row` (never
/// accumulating an intermediate `Vec<Row>`), returning `Ok(true)` when WCOJ
/// handled the clause or `Ok(false)` when declined.
pub(crate) fn try_wcoj_intersect(
    ctx: ExecCtx<'_>,
    rows: &[Row],
    clause: MatchClauseInputs<'_>,
    cap: Option<&mut MatchCap<'_>>,
    reduce: Option<&MatchReduce<'_>>,
    planned_strategy: Option<MatchStrategy>,
    mut on_row: impl FnMut(Row) -> Result<ControlFlow<()>>,
) -> Result<bool> {
    if wcoj_disabled() || clause.optional {
        return Ok(false);
    }
    if planned_strategy != Some(MatchStrategy::WcojIntersect) {
        return Ok(false);
    }
    let [entering] = rows else {
        return Ok(false);
    };

    let bound: HashSet<String> = entering.iter().map(|(k, _)| k.to_string()).collect();
    let stats = GraphStats::new(ctx.graph.base(), ctx.params);
    let Some(plan) = plan_wcoj(clause.patterns, clause.where_clause, &bound, &stats) else {
        return Ok(false);
    };
    let Some(program) = CompiledWcoj::compile(
        ctx,
        clause.patterns,
        clause.where_clause,
        clause.match_mode,
        &plan,
    )?
    else {
        return Ok(false);
    };

    #[cfg(test)]
    WCOJ_ENGAGED.with(|c| c.set(c.get() + 1));

    let n_verts = program.levels.len();
    let n_edges = program.edge_vars.len();
    let residual_scope = match_scope(ctx.graph, entering, clause.patterns);
    let cache = CsrCache::new(ctx.graph)?;
    let mut state = WcojState {
        ctx,
        program,
        cache,
        seen_scratch: UsedSet::default(),
        bound_nodes: vec![0; n_verts],
        bound_rels: vec![0; n_edges],
        used_rels: Vec::with_capacity(n_edges),
        residual_scope,
        sink: WcojSink::Rows {
            entering,
            tail: MatchTail::Finish { reduce },
            cap,
            on_row: &mut on_row,
        },
    };
    state.run(clause.patterns)?;
    count_neighbor_walks(state.cache.store_reads);

    Ok(true)
}
