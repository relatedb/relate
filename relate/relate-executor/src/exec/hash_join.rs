//! Composable HashJoin and SemiMasker SIP operator (generalizing and subsuming hub_join).
//!
//! Two-pattern joins: side A rows are indexed into a charged hash index over one
//! or more shared node variables (`JoinKey`). A `SemiMask` SIP bitset is constructed
//! from side A's keys on the primary shared variable and pushed into side B's
//! candidate/node prefilter (`FarProbe`). Side B streams probe rows candidate-by-candidate,
//! checking relationship uniqueness and residual predicates without buffering probe rows into
//! an unbounded `Vec<Row>`.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::rc::Rc;

use relate_core::{NodeId, Result};
use relate_ir::{path_pattern_vars, MatchMode, PathPattern};
use relate_names::SmallName;
use relate_planner::Basis;

use crate::ctx::ExecCtx;
use crate::hash_seed::IdMap;
use crate::overlay::ExecGraph;
use crate::pattern_walk::{node_candidates, LadderArm, RelFilter, UsedRels, WalkLadder};
use crate::row::{Row, RowRung};
use crate::UsedSet;

use super::expand::{match_node, PathMatch};
use super::far_probe::FarProbe;
use super::feed::RowStream;
use super::graph_stats::{element_estimate, GraphStats, StartEstimate};
use super::one_path::PathFilters;
use super::pattern_policies::{MatchReduce, MatchTail, Matched};
use super::predicate_spec;
use super::profiling::count_hash_join;
use super::pushdown::{residual_ok, MatchCap, Residual};
use super::rel_seek::{first_rel_seek, RelSeek};
use super::rider::BindingSink;
use super::semi_mask::SemiMask;
use super::WalkTallies;

/// Minimum side-A row count before the hash join pays for itself.
const HASH_JOIN_MIN_SIDE_ROWS: usize = 128;

/// Unmeasured cost margin gate against guess prices.
const HASH_JOIN_GUESS_MARGIN: u64 = 2;

#[cfg(test)]
thread_local! {
    pub(crate) static HASH_JOIN_DISABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(crate) static HASH_JOIN_ENGAGED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    pub(crate) static HASH_JOIN_MIN_ROWS: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    pub(crate) static HASH_JOIN_FORCED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Test helper: run `f` with the hash join forced off, restoring flag afterwards.
#[cfg(test)]
pub(crate) fn with_hash_join_disabled<R>(f: impl FnOnce() -> R) -> R {
    super::test_support::with_flag_disabled(&HASH_JOIN_DISABLED, f)
}

/// Test helper: drain the hash join engagement counter.
#[cfg(test)]
pub(crate) fn take_hash_join_engagements() -> u32 {
    HASH_JOIN_ENGAGED.with(|c| c.replace(0))
}

/// Test helper: run `f` with hash join forced to engage regardless of cost gate or row threshold.
#[cfg(test)]
pub(crate) fn with_hash_join_forced<R>(f: impl FnOnce() -> R) -> R {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            HASH_JOIN_FORCED.with(|c| c.set(false));
        }
    }
    HASH_JOIN_FORCED.with(|c| c.set(true));
    let _reset = Reset;
    f()
}

/// Test helper: run `f` with a minimum side-A row threshold override.
#[cfg(test)]
pub(crate) fn with_min_side_rows<R>(min: usize, f: impl FnOnce() -> R) -> R {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            HASH_JOIN_MIN_ROWS.with(|c| c.set(None));
        }
    }
    HASH_JOIN_MIN_ROWS.with(|c| c.set(Some(min)));
    let _reset = Reset;
    f()
}

pub(crate) fn min_side_rows() -> usize {
    #[cfg(test)]
    if let Some(min) = HASH_JOIN_MIN_ROWS.with(std::cell::Cell::get) {
        return min;
    }
    HASH_JOIN_MIN_SIDE_ROWS
}

/// Backward compatibility alias for hub_join.
#[cfg(test)]
pub(crate) fn with_hub_join_disabled<R>(f: impl FnOnce() -> R) -> R {
    with_hash_join_disabled(f)
}

/// Backward compatibility alias for hub_join.
#[cfg(test)]
pub(crate) fn take_hub_join_engagements() -> u32 {
    take_hash_join_engagements()
}

/// Composite or single join key over shared node variables.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum JoinKey {
    Single(NodeId),
    Multi(Vec<NodeId>),
}

/// Detect hash-join applicability: exactly two fixed-length patterns sharing >= 1 node
/// variable and no relationship variables, with no side variable pre-bound in `row`.
fn hash_join_applies<'p>(
    patterns: &'p [PathPattern],
    match_mode: MatchMode,
    row: &Row,
) -> Option<Vec<&'p SmallName>> {
    if patterns.len() != 2 {
        return None;
    }
    if match_mode == MatchMode::RepeatableElements {
        return None;
    }
    for p in patterns {
        if p.nodes.len() < 2
            || p.rels.is_empty()
            || p.rels.len() != p.nodes.len() - 1
            || p.is_shortest_path_function
            || p.needs_gpm()
        {
            return None;
        }
        for r in &p.rels {
            if r.var_length || r.quantified {
                return None;
            }
        }
        for v in path_pattern_vars(p) {
            if row.get_name(v).is_some() {
                return None;
            }
        }
    }

    // Node variables must intersect, and rel variables must NOT intersect.
    let a_nodes: HashSet<&SmallName> = patterns[0]
        .nodes
        .iter()
        .filter_map(|n| n.variable.as_ref())
        .collect();
    let b_nodes: HashSet<&SmallName> = patterns[1]
        .nodes
        .iter()
        .filter_map(|n| n.variable.as_ref())
        .collect();
    let mut shared_nodes: Vec<&SmallName> = a_nodes.intersection(&b_nodes).copied().collect();
    if shared_nodes.is_empty() {
        return None;
    }

    let a_rels: HashSet<&SmallName> = patterns[0]
        .rels
        .iter()
        .filter_map(|r| r.variable.as_ref())
        .collect();
    let b_rels: HashSet<&SmallName> = patterns[1]
        .rels
        .iter()
        .filter_map(|r| r.variable.as_ref())
        .collect();
    if a_rels.intersection(&b_rels).next().is_some() {
        return None;
    }

    shared_nodes.sort();
    Some(shared_nodes)
}

/// Cost gate: join pays when side B's single enumeration is no dearer than
/// side A's nested loop expansions from the bound join key.
fn hash_join_pays(
    ctx: ExecCtx<'_>,
    patterns: &[PathPattern],
    primary_var: &SmallName,
    side_a_rows: usize,
    residual: &Residual<'_>,
) -> bool {
    let side_b = &patterns[1];
    let stats = GraphStats::new(ctx.graph.base(), ctx.params);
    let conjuncts = residual.conjuncts;
    let hub_bound = |name: &str| primary_var == name;
    let unbound = |_: &str| false;
    let hub_idx = side_b
        .nodes
        .iter()
        .position(|n| n.variable.as_ref() == Some(primary_var))
        .expect("primary_var is guaranteed present in side_b");
    let per_hub = element_estimate(&stats, side_b, &hub_bound, conjuncts.iter(), hub_idx).rows;
    let nested = per_hub.saturating_mul(side_a_rows as u64);
    let ends = [0, side_b.nodes.len().saturating_sub(1)];
    let [first, second] =
        ends.map(|end| element_estimate(&stats, side_b, &unbound, conjuncts.iter(), end));
    let full = first.cheaper(second);
    join_beats_nested(full, nested)
}

pub(super) fn is_guess(price: StartEstimate) -> bool {
    price.basis <= Basis::Default
}

pub(super) fn join_beats_nested(full: StartEstimate, nested: u64) -> bool {
    let margin = if is_guess(full) {
        HASH_JOIN_GUESS_MARGIN
    } else {
        1
    };
    full.rows.saturating_mul(margin) <= nested
}

/// Check if relationship types on both sides are explicit, non-empty, and provably disjoint.
fn rel_types_provably_disjoint(patterns: &[PathPattern]) -> bool {
    let mut a_types = HashSet::new();
    for r in &patterns[0].rels {
        if r.types.is_empty() || r.type_expr.is_some() {
            return false;
        }
        for name in r.type_names() {
            a_types.insert(name);
        }
    }
    let mut b_types = HashSet::new();
    for r in &patterns[1].rels {
        if r.types.is_empty() || r.type_expr.is_some() {
            return false;
        }
        for name in r.type_names() {
            b_types.insert(name);
        }
    }
    a_types.is_disjoint(&b_types)
}

/// Check if side A's non-join variables are unused downstream (subsuming ADR-0713 multiplicity semi-join).
fn is_multiplicity_only(
    patterns: &[PathPattern],
    shared_vars: &[&SmallName],
    residual: &Residual<'_>,
    reduce: Option<&MatchReduce<'_>>,
) -> bool {
    if patterns[0].has_path_name() || !rel_types_provably_disjoint(patterns) {
        return false;
    }
    let a_vars: Vec<&SmallName> = path_pattern_vars(&patterns[0]).collect();
    let non_join: HashSet<String> = a_vars
        .into_iter()
        .filter(|v| !shared_vars.contains(v))
        .map(|v| v.to_string())
        .collect();

    let mut used = HashSet::new();
    for conj in residual.conjuncts {
        crate::eval::expr_vars(conj, &mut used);
    }
    if used.iter().any(|v| non_join.contains(v)) {
        return false;
    }

    if non_join.is_empty() {
        return true;
    }

    let Some(r) = reduce else {
        return false;
    };
    match &r.sink {
        super::pattern_policies::ReduceSink::Filter => false,
        super::pattern_policies::ReduceSink::Fold(_) => false,
        super::pattern_policies::ReduceSink::Project(proj) => {
            let mut sink_used = HashSet::new();
            if let Some(where_expr) = r.where_clause {
                crate::eval::expr_vars(where_expr, &mut sink_used);
            }
            super::pushdown::projection_needs(proj.fields(), &mut sink_used);
            !sink_used.iter().any(|v| non_join.contains(v))
        }
    }
}

/// Attempt to engage the generalized hash join at the pattern-0 -> pattern-1 boundary.
#[cfg(test)]
pub(super) fn try_hash_join<'a: 'r, 'r>(
    ctx: ExecCtx<'a>,
    patterns: &'r [PathPattern],
    match_mode: MatchMode,
    row: &'r Row,
    a_rows: &'r Matched,
    residual: &'r Residual<'r>,
) -> Result<Option<RowStream<'r>>> {
    try_hash_join_with_reduce(ctx, patterns, match_mode, row, a_rows, residual, None)
}

/// Attempt to engage generalized hash join, carrying downstream reduce to select BuildTable mode.
pub(super) fn try_hash_join_with_reduce<'a: 'r, 'r>(
    ctx: ExecCtx<'a>,
    patterns: &'r [PathPattern],
    match_mode: MatchMode,
    row: &'r Row,
    a_rows: &'r Matched,
    residual: &'r Residual<'r>,
    reduce: Option<&MatchReduce<'_>>,
) -> Result<Option<RowStream<'r>>> {
    #[cfg(test)]
    if HASH_JOIN_DISABLED.with(std::cell::Cell::get) {
        return Ok(None);
    }

    let Some(shared_vars) = hash_join_applies(patterns, match_mode, row) else {
        return Ok(None);
    };

    #[cfg(test)]
    let forced = HASH_JOIN_FORCED.with(std::cell::Cell::get);
    #[cfg(not(test))]
    let forced = false;

    if !forced && a_rows.len() < min_side_rows() {
        return Ok(None);
    }

    let primary_var = shared_vars[0];
    if !forced && !hash_join_pays(ctx, patterns, primary_var, a_rows.len(), residual) {
        return Ok(None);
    }

    let multiplicity_only = is_multiplicity_only(patterns, &shared_vars, residual, reduce);
    let a_index = HashIndex::build(a_rows.iter(), &shared_vars, multiplicity_only)?;
    let semi_mask = Rc::new(SemiMask::from_rows(a_rows, |(r, _)| {
        row_node_id(r, primary_var)
    })?);

    let b_filters = PathFilters::resolve(ctx.graph, &patterns[1], match_mode);
    let rel_filters = match b_filters {
        PathFilters::Classic { rels, .. } => rels,
        PathFilters::Gpm { .. } => return Ok(None),
    };

    let mut probe = FarProbe::prepare(ctx.graph, &patterns[1], row, ctx.params, residual);
    probe.install_semi_mask((*primary_var).clone(), Rc::clone(&semi_mask));

    let seek = match rel_filters.first() {
        Some(filter) => first_rel_seek(
            ctx.graph,
            &patterns[1],
            &filter.types,
            row,
            ctx.params,
            residual,
        ),
        None => RelSeek::Decline,
    };

    let (forced, rel_seek) = match seek {
        RelSeek::Anchored(anchor, rid) => (Some(anchor), Some(rid)),
        RelSeek::Forced(rid) => (None, Some(rid)),
        RelSeek::Decline => (None, None),
        RelSeek::Gone => {
            count_hash_join(crate::metrics::HashJoinCounters {
                build_rows: a_index.slots as u64,
                probe_rows: 0,
                semi_mask_rejected: semi_mask.rejected(),
            });
            return Ok(Some(RowStream::emitting(std::iter::empty())));
        }
    };

    let (start_k, arm) = if forced.is_none() && rel_seek.is_none() {
        match super::pivot::choose_start(
            ctx.graph,
            &patterns[1],
            row,
            ctx.params,
            residual.conjuncts,
            &RelSeek::Decline,
        ) {
            Some(crate::pattern_walk::Selection::Cheapest(k)) => (k, LadderArm::Cheapest(k)),
            _ => (0, LadderArm::Cheapest(0)),
        }
    } else {
        (0, LadderArm::Cheapest(0))
    };

    let ladder = WalkLadder::new(
        &ctx.graph.seat_prefixes(),
        row,
        &patterns[1],
        arm,
        patterns[1].has_path_name(),
    );
    let entry_bound = crate::row::row_bound(row);
    let spec = predicate_spec::WalkSpec::compile(
        ctx.graph,
        &patterns[1],
        ctx.params,
        residual.conjuncts,
        &entry_bound,
    );
    let b_names = ladder.complete.names().to_vec();
    let a_names: Vec<String> = a_rows
        .first()
        .map(|(r, _)| r.keys().cloned().collect())
        .unwrap_or_default();
    let merge = merged_schema(&a_names, &b_names);

    let mut candidates = match forced {
        Some(anchor) => vec![anchor],
        None => node_candidates(
            ctx.graph,
            &patterns[1].nodes[start_k],
            row,
            ctx.params,
            residual.conjuncts,
        )?,
    };

    if patterns[1].nodes[start_k].variable.as_ref() == Some(primary_var) {
        candidates.retain(|&id| semi_mask.contains(id));
    }

    #[cfg(test)]
    HASH_JOIN_ENGAGED.with(|c| c.set(c.get() + 1));

    if candidates.is_empty() {
        count_hash_join(crate::metrics::HashJoinCounters {
            build_rows: a_index.slots as u64,
            probe_rows: 0,
            semi_mask_rejected: semi_mask.rejected(),
        });
        return Ok(Some(RowStream::emitting(std::iter::empty())));
    }

    Ok(Some(RowStream::emitting(HashFanOut {
        ctx,
        index: a_index,
        semi_mask,
        join_vars: shared_vars,
        merge,
        residual,
        base_row: row.clone(),
        candidates: candidates.into_iter(),
        pending: VecDeque::new(),
        pending_charge: relate_core::tokens::WorkspaceCharge::empty(),
        probe,
        pattern: &patterns[1],
        rel_filters,
        rel_seek,
        ladder,
        start_k,
        spec,
        probe_rows: 0,
        finished: false,
    })))
}

/// The join's entry point from match_clause pattern loop.
#[allow(clippy::too_many_arguments)]
pub(super) fn hash_join_answer<'a: 'r, 'r>(
    ctx: ExecCtx<'a>,
    patterns: &'r [PathPattern],
    match_mode: MatchMode,
    base: &'r Row,
    current: &'r Matched,
    residual: &'r Residual<'r>,
    reduce: Option<&MatchReduce<'_>>,
    mut cap: Option<&mut MatchCap<'_>>,
) -> Result<Option<Vec<Row>>> {
    let Some(mut stream) =
        try_hash_join_with_reduce(ctx, patterns, match_mode, base, current, residual, reduce)?
    else {
        return Ok(None);
    };

    let tail = MatchTail::Finish { reduce };
    let mut out = Vec::new();
    while let Some(batch) = stream.next_batch()? {
        for row in batch {
            if let Some(finished) = tail.finish_row(ctx.graph, row, cap.as_deref_mut())? {
                out.push(finished);
                if cap.as_ref().is_some_and(|c| c.full()) {
                    drop(stream);
                    return Ok(Some(out));
                }
            }
        }
    }
    Ok(Some(out))
}

enum PendingProbe {
    Multiplicity {
        b_row: Row,
        remaining: u64,
    },
    Rows {
        b_row: Row,
        b_used: UsedSet,
        key: JoinKey,
        next_idx: usize,
    },
}

/// Streaming probe fan-out: streams candidate by candidate, merging matching rows directly
/// into the output batch stream without retaining an unbounded buffer of side B rows.
struct HashFanOut<'a, 'r> {
    ctx: ExecCtx<'a>,
    index: HashIndex<'r>,
    semi_mask: Rc<SemiMask>,
    join_vars: Vec<&'r SmallName>,
    merge: HashMerge,
    residual: &'r Residual<'r>,
    base_row: Row,
    candidates: std::vec::IntoIter<NodeId>,
    pending: VecDeque<PendingProbe>,
    pending_charge: relate_core::tokens::WorkspaceCharge,
    probe: FarProbe,
    pattern: &'r PathPattern,
    rel_filters: Vec<RelFilter>,
    rel_seek: Option<relate_core::RelId>,
    ladder: WalkLadder,
    start_k: usize,
    spec: predicate_spec::WalkSpec,
    probe_rows: u64,
    finished: bool,
}

impl Drop for HashFanOut<'_, '_> {
    fn drop(&mut self) {
        count_hash_join(crate::metrics::HashJoinCounters {
            build_rows: self.index.slots as u64,
            probe_rows: self.probe_rows,
            semi_mask_rejected: self.semi_mask.rejected(),
        });
    }
}

impl Iterator for HashFanOut<'_, '_> {
    type Item = Result<Row>;

    fn next(&mut self) -> Option<Result<Row>> {
        loop {
            if let Err(err) = self.ctx.graph.cancel_tick() {
                self.finished = true;
                return Some(Err(err));
            }
            while let Some(front) = self.pending.front_mut() {
                match front {
                    PendingProbe::Multiplicity { b_row, remaining } => {
                        if *remaining > 0 {
                            *remaining -= 1;
                            let row = b_row.clone();
                            if *remaining == 0 {
                                self.pending.pop_front();
                                if self.pending.is_empty() {
                                    self.pending_charge =
                                        relate_core::tokens::WorkspaceCharge::empty();
                                }
                            }
                            return Some(Ok(row));
                        } else {
                            self.pending.pop_front();
                            if self.pending.is_empty() {
                                self.pending_charge = relate_core::tokens::WorkspaceCharge::empty();
                            }
                        }
                    }
                    PendingProbe::Rows {
                        b_row,
                        b_used,
                        key,
                        next_idx,
                    } => {
                        let BuildTable::Rows(by_key) = &self.index.table else {
                            unreachable!();
                        };
                        let Some(a_entries) = by_key.get(key) else {
                            self.pending.pop_front();
                            if self.pending.is_empty() {
                                self.pending_charge = relate_core::tokens::WorkspaceCharge::empty();
                            }
                            continue;
                        };
                        while *next_idx < a_entries.len() {
                            let (a_row, a_used) = a_entries[*next_idx];
                            *next_idx += 1;
                            if !a_used.is_disjoint(b_used) {
                                continue;
                            }
                            let mut merged = a_row.clone();
                            merged.stamp(
                                &self.merge.rung,
                                self.merge
                                    .fresh_slots
                                    .iter()
                                    .map(|&s| b_row.values()[s].clone()),
                            );
                            for &s in &self.merge.bound_slots {
                                merged.insert(
                                    self.merge.b_names[s].clone(),
                                    b_row.values()[s].clone(),
                                );
                            }
                            match residual_ok(
                                self.ctx.graph,
                                &merged,
                                self.ctx.params,
                                self.residual,
                            ) {
                                Ok(true) => return Some(Ok(merged)),
                                Ok(false) => continue,
                                Err(err) => return Some(Err(err)),
                            }
                        }
                        self.pending.pop_front();
                        if self.pending.is_empty() {
                            self.pending_charge = relate_core::tokens::WorkspaceCharge::empty();
                        }
                    }
                }
            }

            if self.finished {
                return None;
            }
            let Some(cand) = self.candidates.next() else {
                self.finished = true;
                return None;
            };

            if let Err(err) = self.expand_candidate(cand) {
                self.finished = true;
                return Some(Err(err));
            }
        }
    }
}

impl HashFanOut<'_, '_> {
    fn expand_candidate(&mut self, cand: NodeId) -> Result<()> {
        self.ctx.graph.cancel_tick()?;
        let tallies = WalkTallies::default();
        let pm = PathMatch {
            graph: self.ctx.graph,
            path: self.pattern,
            params: self.ctx.params,
            residual: self.residual,
            probe: &self.probe,
            rel_seek: self.rel_seek,
            spec: &self.spec,
            ladder: &self.ladder,
            tallies: &tallies,
            rel_filters: &self.rel_filters,
        };

        let mut sink = HashProbeSink {
            index: &self.index,
            join_vars: &self.join_vars,
            residual: self.residual,
            params: self.ctx.params,
            pending: &mut self.pending,
            pending_charge: &mut self.pending_charge,
            probe_rows: &mut self.probe_rows,
        };

        if self.start_k == 0 {
            match_node(
                &pm,
                0,
                self.base_row.clone(),
                UsedRels::default(),
                Some(cand),
                &mut sink,
            )
        } else {
            let k = self.start_k;
            let np = &self.pattern.nodes[k];
            let gate = self.spec.gate_spec(np, &self.base_row);
            if !predicate_spec::candidate_ok(self.ctx.graph, gate, cand)? {
                return Ok(());
            }
            if !predicate_spec::admit(
                self.ctx.graph,
                gate,
                cand,
                np,
                &self.base_row,
                self.ctx.params,
            )? {
                return Ok(());
            }
            let mut row2 = self.base_row.clone();
            let node_rung = &self.ladder.node[k];
            if !crate::pattern_walk::bind_pattern_node(
                self.ctx.graph,
                &mut row2,
                np,
                cand,
                k,
                self.pattern.has_path_name(),
                node_rung,
            ) {
                return Ok(());
            }
            let ready = super::pushdown::ready_conjuncts(
                self.residual,
                &self.base_row,
                np.variable.as_ref(),
                self.spec.settled_conjuncts(),
            );
            if !super::pushdown::conjuncts_hold(self.ctx.graph, &row2, &ready, self.ctx.params)? {
                return Ok(());
            }
            crate::ctx::phase_walk(|| {
                super::pivot::match_backward(&pm, k, k, cand, row2, UsedRels::default(), &mut sink)
            })
        }
    }
}

struct HashProbeSink<'s, 'a, 'r> {
    index: &'s HashIndex<'r>,
    join_vars: &'s [&'r SmallName],
    residual: &'r Residual<'r>,
    params: &'a BTreeMap<String, relate_core::Value>,
    pending: &'s mut VecDeque<PendingProbe>,
    pending_charge: &'s mut relate_core::tokens::WorkspaceCharge,
    probe_rows: &'s mut u64,
}

impl BindingSink for HashProbeSink<'_, '_, '_> {
    fn offer(&mut self, graph: &ExecGraph<'_>, b_row: Row, used: &UsedRels) -> Result<()> {
        *self.probe_rows += 1;
        let key = row_join_key(&b_row, self.join_vars);
        match &self.index.table {
            BuildTable::Rows(by_key) => {
                if by_key.contains_key(&key) {
                    self.pending.push_back(PendingProbe::Rows {
                        b_row,
                        b_used: used.to_set(),
                        key,
                        next_idx: 0,
                    });
                    self.pending_charge.resize_with(|| {
                        crate::workspace::buffer_bytes(
                            self.pending.len(),
                            std::mem::size_of::<PendingProbe>() as u64,
                        )
                    })?;
                }
            }
            BuildTable::Multiplicity(counts) => {
                if let Some(&count) = counts.get(&key) {
                    if count > 0 && residual_ok(graph, &b_row, self.params, self.residual)? {
                        self.pending.push_back(PendingProbe::Multiplicity {
                            b_row,
                            remaining: count,
                        });
                        self.pending_charge.resize_with(|| {
                            crate::workspace::buffer_bytes(
                                self.pending.len(),
                                std::mem::size_of::<PendingProbe>() as u64,
                            )
                        })?;
                    }
                }
            }
        }
        Ok(())
    }

    fn halted(&self) -> bool {
        false
    }

    fn id_order_saturated(&self, _var: &relate_names::SmallName) -> bool {
        false
    }
}

/// The build table representation: either full rows, or multiplicity-only (subsuming ADR-0713).
enum BuildTable<'a> {
    Rows(IdMap<JoinKey, Vec<&'a (Row, UsedSet)>>),
    Multiplicity(IdMap<JoinKey, u64>),
}

/// The join's build side: indexed by JoinKey, memory charged via WorkspaceCharge.
struct HashIndex<'a> {
    table: BuildTable<'a>,
    #[allow(dead_code)]
    charge: relate_core::tokens::WorkspaceCharge,
    slots: usize,
}

impl<'a> HashIndex<'a> {
    fn build(
        rows: impl Iterator<Item = &'a (Row, UsedSet)>,
        join_vars: &[&SmallName],
        multiplicity_only: bool,
    ) -> Result<Self> {
        if multiplicity_only {
            let mut counts: IdMap<JoinKey, u64> = IdMap::default();
            let mut slots = 0;
            let mut charge = relate_core::tokens::WorkspaceCharge::empty();
            for pair in rows {
                let key = row_join_key(&pair.0, join_vars);
                match counts.entry(key) {
                    std::collections::hash_map::Entry::Occupied(mut occ) => {
                        *occ.get_mut() += 1;
                    }
                    std::collections::hash_map::Entry::Vacant(vac) => {
                        vac.insert(1);
                    }
                }
                slots += 1;
                charge.resize_with(|| {
                    crate::workspace::map_entries_bytes(counts.len())
                        + crate::workspace::buffer_bytes(slots, 16)
                })?;
            }
            Ok(Self {
                table: BuildTable::Multiplicity(counts),
                charge,
                slots,
            })
        } else {
            const SLOT: u64 = size_of::<&(Row, UsedSet)>() as u64;
            let mut by_key: IdMap<JoinKey, Vec<&'a (Row, UsedSet)>> = IdMap::default();
            let mut charge = relate_core::tokens::WorkspaceCharge::empty();
            let mut slots = 0;
            for pair in rows {
                let key = row_join_key(&pair.0, join_vars);
                by_key.entry(key).or_default().push(pair);
                slots += 1;
                charge.resize_with(|| {
                    crate::workspace::map_entries_bytes(by_key.len())
                        + crate::workspace::buffer_bytes(slots, SLOT)
                })?;
            }
            Ok(Self {
                table: BuildTable::Rows(by_key),
                charge,
                slots,
            })
        }
    }
}

/// Merged-row schema mapping.
struct HashMerge {
    rung: RowRung,
    fresh_slots: Vec<usize>,
    bound_slots: Vec<usize>,
    b_names: Vec<String>,
}

fn merged_schema(a_names: &[String], b_names: &[String]) -> HashMerge {
    let mut merged_names = a_names.to_vec();
    let mut fresh_slots = Vec::new();
    let mut bound_slots = Vec::new();
    for (slot, name) in b_names.iter().enumerate() {
        if a_names.iter().any(|bound| bound == name) {
            bound_slots.push(slot);
        } else {
            fresh_slots.push(slot);
            merged_names.push(name.clone());
        }
    }
    HashMerge {
        rung: RowRung::from_names(&merged_names),
        fresh_slots,
        bound_slots,
        b_names: b_names.to_vec(),
    }
}

pub(crate) fn try_row_node_id(row: &Row, var: &SmallName) -> Option<NodeId> {
    match row.get_name(var)? {
        relate_core::Value::Node(n) => Some(n.id),
        _ => None,
    }
}

pub(crate) fn try_row_join_key(row: &Row, vars: &[&SmallName]) -> Option<JoinKey> {
    if vars.len() == 1 {
        Some(JoinKey::Single(try_row_node_id(row, vars[0])?))
    } else {
        let mut ids = Vec::with_capacity(vars.len());
        for &v in vars {
            ids.push(try_row_node_id(row, v)?);
        }
        Some(JoinKey::Multi(ids))
    }
}

pub(crate) fn row_join_key(row: &Row, vars: &[&SmallName]) -> JoinKey {
    if vars.len() == 1 {
        JoinKey::Single(row_node_id(row, vars[0]))
    } else {
        JoinKey::Multi(vars.iter().map(|&v| row_node_id(row, v)).collect())
    }
}

pub(crate) fn row_node_id(row: &Row, var: &SmallName) -> NodeId {
    crate::pattern_walk::classify(Some(var), row, crate::pattern_walk::node_id)
        .bound_id()
        .expect("a bound join variable always holds a node")
}
