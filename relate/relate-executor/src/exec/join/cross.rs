//! Cross-clause composable HashJoin and SemiMask SIP operator across `MATCH ... WITH ... MATCH`.
//!
//! Subsumes nested-loop re-expansion across clause boundaries (`SNW q7`) by evaluating the
//! second pattern once into `BuildTable::Multiplicity` or `BuildTable::Rows` with a dense
//! `SemiMask` pushed into the scan/probe, and streaming rows through without buffering
//! an unbounded `Vec<Row>` (ADR-0555).

use std::collections::HashSet;
use std::rc::Rc;

use relate_core::Result;
use relate_ir::{path_pattern_vars, Expr, MatchMode, PathPattern};
use relate_names::SmallName;
use relate_planner::Basis;

use crate::ctx::ExecCtx;
use crate::exec::match_clause::MatchClauseInputs;
use crate::exec::sink::SinkProjection;
use crate::hash_seed::IdMap;
use crate::overlay::ExecGraph;
use crate::pattern_walk::{node_candidates, LadderArm, UsedRels, WalkLadder};
use crate::row::Row;

use crate::exec::expand::{match_node, PathMatch};
use crate::exec::far_probe::FarProbe;
use crate::exec::graph_stats::{element_estimate, GraphStats};
use crate::exec::one_path::PathFilters;
use crate::exec::pattern_policies::{MatchReduce, MatchTail, ReduceSink};
use crate::exec::predicate_spec;
use crate::exec::profiling::count_hash_join;
use crate::exec::pushdown::{flatten_and_owned, residual_ok, MatchCap, Residual};
use crate::exec::rel_seek::{first_rel_seek, RelSeek};
use crate::exec::rider::BindingSink;
use crate::exec::WalkTallies;

use super::index::JoinKey;
use super::semi_mask::SemiMask;
use super::{min_side_rows, try_row_join_key, try_row_node_id};

/// Reverse a linear path pattern so its endpoints and relationship directions flip.
fn reverse_path(path: &mut PathPattern) {
    path.nodes.reverse();
    path.rels.reverse();
    for rel in &mut path.rels {
        rel.direction = rel.direction.flip();
    }
    if path.elements.len() == path.nodes.len() + path.rels.len() {
        path.elements.reverse();
        for element in &mut path.elements {
            if let relate_ir::PatternElement::Relationship(rel) = element {
                rel.direction = rel.direction.flip();
            }
        }
    }
}

/// Detect cross-clause hash-join applicability: `rows` binds one or more node variables
/// in `patterns`, with no rel variable intersection and supported pattern shapes.
fn cross_clause_applies<'p>(
    patterns: &'p [PathPattern],
    match_mode: MatchMode,
    rows: &[Row],
    where_clause: Option<&Expr>,
) -> Option<Vec<&'p SmallName>> {
    if patterns.len() != 1 || rows.is_empty() {
        return None;
    }
    if match_mode == MatchMode::RepeatableElements {
        return None;
    }
    let p = &patterns[0];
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
        if let Some(v) = &r.variable {
            if rows[0].get_name(v).is_some() {
                return None;
            }
        }
    }

    if let Some(w) = where_clause {
        let pat_vars: HashSet<String> = path_pattern_vars(p).map(|v| v.to_string()).collect();
        if !relate_ir::all_vars_satisfy(w, |v| pat_vars.contains(v)) {
            return None;
        }
    }

    let mut shared = Vec::new();
    for n in &p.nodes {
        if let Some(v) = &n.variable {
            let any_bound = rows.iter().any(|r| r.get_name(v).is_some());
            if !any_bound {
                continue;
            }
            let all_nodes = rows
                .iter()
                .all(|r| matches!(r.get_name(v), Some(relate_core::Value::Node(_))));
            if !all_nodes {
                return None;
            }
            if !shared.contains(&v) {
                shared.push(v);
            }
        }
    }
    if p.rels.iter().any(|r| {
        r.variable
            .as_ref()
            .is_some_and(|v| rows.iter().any(|row| row.get_name(v).is_some()))
    }) {
        return None;
    }
    if shared.is_empty() {
        return None;
    }
    shared.sort();
    Some(shared)
}

pub(crate) fn cross_clause_hash_join_eligible_and_pays(
    graph: &ExecGraph<'_>,
    rows: &[Row],
    patterns: &[PathPattern],
    where_clause: Option<&Expr>,
    params: &std::collections::BTreeMap<String, relate_core::Value>,
) -> bool {
    if rows.len() < min_side_rows() {
        return false;
    }
    let Some(shared_vars) = cross_clause_applies(
        patterns,
        MatchMode::DifferentRelationships,
        rows,
        where_clause,
    ) else {
        return false;
    };
    let conjuncts = where_clause.map(flatten_and_owned).unwrap_or_default();
    let exec_ctx = ExecCtx::new(graph, params);
    cross_clause_hash_join_pays(exec_ctx, patterns, &shared_vars, &conjuncts, rows.len())
}

fn per_row_expand_cost(pat: &PathPattern, stats: &GraphStats<'_>) -> u64 {
    if pat.rels.is_empty() {
        return 1;
    }
    let seed_is_start = relate_planner::seed_on_rel_start(&pat.rels[0], false);
    let deg = relate_planner::apply_degree(1, &pat.nodes[1], &pat.rels[0], seed_is_start, stats);
    deg.max(1) as u64
}

/// Cost gate: cross-clause hash join pays when the actual build cost of evaluating `pat`
/// starting from the cheapest selective end beats nested-loop expansion per row.
fn cross_clause_hash_join_pays(
    ctx: ExecCtx<'_>,
    patterns: &[PathPattern],
    shared_vars: &[&SmallName],
    conjuncts: &[Expr],
    row_count: usize,
) -> bool {
    let pat = &patterns[0];
    let stats = GraphStats::new(ctx.graph.base(), ctx.params);
    let per_row = per_row_expand_cost(pat, &stats);
    let nested_cost = per_row.saturating_mul(row_count as u64);

    let unbound = |_: &str| false;
    let n_nodes = pat.nodes.len();
    if n_nodes < 2 {
        return false;
    }
    let ends = [0, n_nodes - 1];
    let [est0, est1] =
        ends.map(|end| element_estimate(&stats, pat, &unbound, conjuncts.iter(), end));

    let is_shared_0 = pat.nodes[0]
        .variable
        .as_ref()
        .is_some_and(|v| shared_vars.contains(&v));
    let is_shared_1 = pat.nodes[n_nodes - 1]
        .variable
        .as_ref()
        .is_some_and(|v| shared_vars.contains(&v));

    let unshared_selective_cost = match (!is_shared_0, !is_shared_1) {
        (true, false) if !matches!(est0.basis, Basis::Rank) => Some(est0.rows),
        (false, true) if !matches!(est1.basis, Basis::Rank) => Some(est1.rows),
        (true, true) => {
            let s0 = !matches!(est0.basis, Basis::Rank);
            let s1 = !matches!(est1.basis, Basis::Rank);
            match (s0, s1) {
                (true, true) => Some(est0.cheaper(est1).rows),
                (true, false) => Some(est0.rows),
                (false, true) => Some(est1.rows),
                (false, false) => None,
            }
        }
        _ => None,
    };

    let Some(unshared_cost) = unshared_selective_cost else {
        // If pat has no selective unshared end, decline cleanly so cross.rs never
        // scans an unindexed/unlabelled population when rows.len() is smaller.
        return false;
    };

    let hash_join_cost = unshared_cost.saturating_add(row_count as u64);
    hash_join_cost <= nested_cost
}

/// Check if pattern-internal variables are unused downstream, allowing `BuildTable::Multiplicity`.
fn is_multiplicity_downstream(
    patterns: &[PathPattern],
    shared_vars: &[&SmallName],
    conjuncts: &[Expr],
    projection: Option<&SinkProjection<'_>>,
    reduce: Option<&MatchReduce<'_>>,
) -> bool {
    let mut internal = HashSet::new();
    for p in patterns {
        if p.has_path_name()
            || p.nodes.iter().any(|n| n.where_clause.is_some())
            || p.rels.iter().any(|r| r.where_clause.is_some())
        {
            return false;
        }
        for v in path_pattern_vars(p) {
            if !shared_vars.contains(&v) {
                internal.insert(v.to_string());
            }
        }
    }
    if internal.is_empty() {
        return true;
    }
    if projection.is_none() && reduce.is_none() {
        return false;
    }

    let mut used = HashSet::new();
    for c in conjuncts {
        crate::eval::expr_vars(c, &mut used);
    }
    if let Some(proj) = projection {
        crate::exec::pushdown::projection_needs(proj.fields(), &mut used);
    }
    if let Some(r) = reduce {
        match &r.sink {
            ReduceSink::Filter => return false,
            ReduceSink::Fold(_) => return false,
            ReduceSink::Project(proj) => {
                if let Some(w) = r.where_clause {
                    crate::eval::expr_vars(w, &mut used);
                }
                crate::exec::pushdown::projection_needs(proj.fields(), &mut used);
            }
        }
    }
    !used.iter().any(|v| internal.contains(v))
}

struct CrossBuildSink<'a> {
    graph: &'a ExecGraph<'a>,
    shared_vars: &'a [&'a SmallName],
    multiplicity_only: bool,
    counts: IdMap<JoinKey, u64>,
    rows: IdMap<JoinKey, Vec<Row>>,
    build_rows: u64,
    charge: crate::overlay::RetainedTotal,
}

impl BindingSink for CrossBuildSink<'_> {
    fn offer(&mut self, _graph: &ExecGraph<'_>, row: Row, _used: &UsedRels) -> Result<()> {
        let Some(key) = try_row_join_key(&row, self.shared_vars) else {
            return Ok(());
        };
        self.build_rows += 1;
        if self.multiplicity_only {
            let existed = self.counts.contains_key(&key);
            *self.counts.entry(key).or_default() += 1;
            if !existed {
                self.charge
                    .add_bytes(self.graph, crate::workspace::map_entries_bytes(1))?;
            }
        } else {
            self.charge.add_row(self.graph, row.values())?;
            let existed = self.rows.contains_key(&key);
            self.rows.entry(key).or_default().push(row);
            if !existed {
                self.charge
                    .add_bytes(self.graph, crate::workspace::map_entries_bytes(1))?;
            }
        }
        Ok(())
    }

    fn halted(&self) -> bool {
        false
    }

    fn id_order_saturated(&self, _var: &SmallName) -> bool {
        false
    }
}

/// Attempt to engage cross-clause HashJoin across `MATCH ... WITH ... MATCH`.
pub(crate) fn try_cross_clause_hash_join(
    ctx: ExecCtx<'_>,
    rows: &[Row],
    clause: MatchClauseInputs<'_>,
    mut cap: Option<&mut MatchCap<'_>>,
    projection: Option<&SinkProjection<'_>>,
    reduce: Option<&MatchReduce<'_>>,
) -> Result<Option<Vec<Row>>> {
    let MatchClauseInputs {
        optional,
        match_mode,
        patterns,
        where_clause,
    } = clause;

    if optional {
        return Ok(None);
    }

    #[cfg(test)]
    if super::HASH_JOIN_DISABLED.with(std::cell::Cell::get) {
        return Ok(None);
    }

    let Some(shared_vars) = cross_clause_applies(patterns, match_mode, rows, where_clause) else {
        return Ok(None);
    };

    #[cfg(test)]
    let forced = super::HASH_JOIN_FORCED.with(std::cell::Cell::get);
    #[cfg(not(test))]
    let forced = false;

    if !forced && rows.len() < min_side_rows() {
        return Ok(None);
    }

    let conjuncts = where_clause.map(flatten_and_owned).unwrap_or_default();
    let primary_var = shared_vars[0];
    if !forced && !cross_clause_hash_join_pays(ctx, patterns, &shared_vars, &conjuncts, rows.len())
    {
        return Ok(None);
    }

    let semi_mask = Rc::new(SemiMask::from_rows(
        rows.iter().filter_map(|r| try_row_node_id(r, primary_var)),
        |&id| id,
    )?);

    let unbound = |_: &str| false;
    let stats = GraphStats::new(ctx.graph.base(), ctx.params);
    let n_nodes = patterns[0].nodes.len();
    let est0 = element_estimate(&stats, &patterns[0], &unbound, conjuncts.iter(), 0);
    let est1 = element_estimate(
        &stats,
        &patterns[0],
        &unbound,
        conjuncts.iter(),
        n_nodes - 1,
    );

    let should_reverse = est1.rows < est0.rows;
    let mut pat = patterns[0].clone();
    if should_reverse {
        reverse_path(&mut pat);
    }

    let empty_row = Row::new();
    let scope =
        crate::exec::pushdown::match_scope(ctx.graph, &empty_row, std::slice::from_ref(&pat));
    let residual = Residual {
        conjuncts: &conjuncts,
        scope: &scope,
    };

    let filters = PathFilters::resolve(ctx.graph, &pat, match_mode);
    let rel_filters = match filters {
        PathFilters::Classic { rels, .. } => rels,
        PathFilters::Gpm { .. } => return Ok(None),
    };

    let mut probe = FarProbe::prepare(ctx.graph, &pat, &empty_row, ctx.params, &residual);
    for var in &shared_vars {
        probe.install_semi_mask((**var).clone(), Rc::clone(&semi_mask));
    }

    let seek = match rel_filters.first() {
        Some(filter) => first_rel_seek(
            ctx.graph,
            &pat,
            &filter.types,
            &empty_row,
            ctx.params,
            &residual,
        ),
        None => RelSeek::Decline,
    };

    let (forced_cand, rel_seek) = match seek {
        RelSeek::Anchored(anchor, rid) => (Some(anchor), Some(rid)),
        RelSeek::Forced(rid) => (None, Some(rid)),
        RelSeek::Decline => (None, None),
        RelSeek::Gone => {
            count_hash_join(crate::metrics::HashJoinCounters {
                build_rows: 0,
                probe_rows: rows.len() as u64,
                semi_mask_rejected: semi_mask.rejected(),
            });
            return Ok(Some(Vec::new()));
        }
    };

    let ladder = WalkLadder::new(
        &ctx.graph.seat_prefixes(),
        &empty_row,
        &pat,
        LadderArm::Cheapest(0),
        pat.has_path_name(),
    );
    let entry_bound = crate::row::row_bound(&empty_row);
    let spec = predicate_spec::WalkSpec::compile(
        ctx.graph,
        &pat,
        ctx.params,
        residual.conjuncts,
        &entry_bound,
    );

    let mut candidates = match forced_cand {
        Some(anchor) => vec![anchor],
        None => node_candidates(
            ctx.graph,
            &pat.nodes[0],
            &empty_row,
            ctx.params,
            residual.conjuncts,
        )?,
    };

    if pat.nodes[0].variable.as_ref() == Some(primary_var) {
        candidates.retain(|&id| semi_mask.contains(id));
    }

    #[cfg(test)]
    super::HASH_JOIN_ENGAGED.with(|c| c.set(c.get() + 1));

    let multiplicity_only =
        is_multiplicity_downstream(patterns, &shared_vars, &conjuncts, projection, reduce);

    let mut build_sink = CrossBuildSink {
        graph: ctx.graph,
        shared_vars: &shared_vars,
        multiplicity_only,
        counts: IdMap::default(),
        rows: IdMap::default(),
        build_rows: 0,
        charge: ctx.graph.retain_bytes(0)?,
    };

    let tallies = WalkTallies::default();
    let pm = PathMatch {
        graph: ctx.graph,
        path: &pat,
        params: ctx.params,
        residual: &residual,
        probe: &probe,
        rel_seek,
        spec: &spec,
        ladder: &ladder,
        tallies: &tallies,
        rel_filters: &rel_filters,
    };

    for cand in candidates {
        ctx.graph.cancel_tick()?;
        match_node(
            &pm,
            0,
            empty_row.clone(),
            UsedRels::default(),
            Some(cand),
            &mut build_sink,
        )?;
    }

    count_hash_join(crate::metrics::HashJoinCounters {
        build_rows: build_sink.build_rows,
        probe_rows: rows.len() as u64,
        semi_mask_rejected: semi_mask.rejected(),
    });

    let tail = MatchTail::Finish { reduce };
    let mut out = Vec::new();
    let mut out_charge = ctx.graph.retain_bytes(0)?;

    for row in rows {
        ctx.graph.cancel_tick()?;
        let Some(key) = try_row_join_key(row, &shared_vars) else {
            continue;
        };
        if multiplicity_only {
            if let Some(&count) = build_sink.counts.get(&key) {
                for _ in 0..count {
                    if let Some(finished) =
                        tail.finish_row(ctx.graph, row.clone(), cap.as_deref_mut())?
                    {
                        out_charge.add_row(ctx.graph, finished.values())?;
                        out.push(finished);
                        if cap.as_ref().is_some_and(|c| c.full()) {
                            return Ok(Some(out));
                        }
                    }
                }
            }
        } else if let Some(matched_rows) = build_sink.rows.get(&key) {
            for m in matched_rows {
                let mut merged = row.clone();
                for (k, v) in m.iter() {
                    if !merged.contains_key(k) {
                        merged.insert(k.to_string(), v.clone());
                    }
                }
                if residual_ok(ctx.graph, &merged, ctx.params, &residual)? {
                    if let Some(finished) =
                        tail.finish_row(ctx.graph, merged, cap.as_deref_mut())?
                    {
                        out_charge.add_row(ctx.graph, finished.values())?;
                        out.push(finished);
                        if cap.as_ref().is_some_and(|c| c.full()) {
                            return Ok(Some(out));
                        }
                    }
                }
            }
        }
    }

    Ok(Some(out))
}
