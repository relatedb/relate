//! Junction-split HashJoin and SemiMask SIP operator over Var-Length / Frontier NFA legs (`SNW q3`/`q4`).
//!
//! Subsumes `origin/perf/rel8-2242-qpp-memo` by splitting a single path pattern at junction
//! node `c` separating a fixed leg `L_fixed` and a var-length/QPP leg `L_var`, evaluating
//! the var-length leg once into `BuildTable` keyed on `c`, constructing a `SemiMask` on `c`,
//! and streaming the fixed leg with `SemiMask` pushed down into `c`.

use std::collections::HashSet;
use std::rc::Rc;

use relate_core::{NodeId, Result};
use relate_ir::{path_pattern_vars, Expr, MatchMode, PathPattern};
use relate_names::SmallName;

use crate::ctx::ExecCtx;
use crate::exec::match_clause::MatchClauseInputs;
use crate::exec::sink::SinkProjection;
use crate::hash_seed::IdMap;
use crate::overlay::ExecGraph;
use crate::pattern_walk::UsedRels;
use crate::row::Row;
use crate::UsedSet;

use super::semi_mask::SemiMask;
use super::{min_side_rows, row_node_id};
use crate::exec::expand::match_resolved_path;
use crate::exec::one_path::{match_one_path, PathFilters};
use crate::exec::pattern_policies::{MatchReduce, MatchTail, ReduceSink};
use crate::exec::profiling::count_hash_join;
use crate::exec::pushdown::{flatten_and_owned, match_scope, MatchCap, Residual};
use crate::exec::rider::BindingSink;

struct JunctionSplit<'a> {
    index: usize,
    fixed_on_left: bool,
    junction_var: &'a SmallName,
}

fn legs_share_non_junction_vars(pattern: &PathPattern, j: usize, junction_var: &SmallName) -> bool {
    let mut left_vars = HashSet::new();
    for n in &pattern.nodes[0..j] {
        if let Some(v) = &n.variable {
            left_vars.insert(v);
        }
    }
    for r in &pattern.rels[0..j] {
        if let Some(v) = &r.variable {
            left_vars.insert(v);
        }
    }
    if left_vars.contains(&junction_var) {
        return true;
    }
    for n in &pattern.nodes[j + 1..] {
        if let Some(v) = &n.variable {
            if v == junction_var || left_vars.contains(v) {
                return true;
            }
        }
    }
    for r in &pattern.rels[j..] {
        if let Some(v) = &r.variable {
            if v == junction_var || left_vars.contains(v) {
                return true;
            }
        }
    }
    false
}

/// Detect splittable pattern: single pattern with junction node `c` separating
/// fixed-length hops and var-length/QPP hops.
fn detect_junction_split<'a>(pattern: &'a PathPattern) -> Option<JunctionSplit<'a>> {
    if pattern.nodes.len() < 3
        || pattern.rels.len() < 2
        || pattern.is_shortest_path_function
        || pattern.has_path_name()
    {
        return None;
    }
    if !pattern.elements.is_empty()
        && pattern.elements.len() != pattern.nodes.len() + pattern.rels.len()
    {
        return None;
    }

    // Try finding junction node j where one side is purely fixed and the other has var-length.
    for j in 1..pattern.nodes.len() - 1 {
        let Some(junction_var) = pattern.nodes[j].variable.as_ref() else {
            continue;
        };

        if legs_share_non_junction_vars(pattern, j, junction_var) {
            continue;
        }

        let left_fixed = pattern.rels[0..j]
            .iter()
            .all(|r| !r.var_length && !r.quantified);
        let right_has_var = pattern.rels[j..]
            .iter()
            .any(|r| r.var_length || r.quantified);

        if left_fixed && right_has_var {
            return Some(JunctionSplit {
                index: j,
                fixed_on_left: true,
                junction_var,
            });
        }

        let left_has_var = pattern.rels[0..j]
            .iter()
            .any(|r| r.var_length || r.quantified);
        let right_fixed = pattern.rels[j..]
            .iter()
            .all(|r| !r.var_length && !r.quantified);

        if left_has_var && right_fixed {
            return Some(JunctionSplit {
                index: j,
                fixed_on_left: false,
                junction_var,
            });
        }
    }

    None
}

/// Check if relationship types between two legs are explicit, non-empty, and disjoint.
fn legs_rel_types_disjoint(fixed: &PathPattern, var: &PathPattern) -> bool {
    let mut fixed_types = HashSet::new();
    for r in &fixed.rels {
        if r.types.is_empty() || r.type_expr.is_some() {
            return false;
        }
        for name in r.type_names() {
            fixed_types.insert(name);
        }
    }
    let mut var_types = HashSet::new();
    for r in &var.rels {
        if r.types.is_empty() || r.type_expr.is_some() {
            return false;
        }
        for name in r.type_names() {
            var_types.insert(name);
        }
    }
    fixed_types.is_disjoint(&var_types)
}

/// Check if expression references any variable in `vars`.
fn expr_references_any(expr: &Expr, vars: &HashSet<String>) -> bool {
    let mut used = HashSet::new();
    crate::eval::expr_vars(expr, &mut used);
    used.iter().any(|v| vars.contains(v))
}

/// Combine expressions with AND.
fn combine_and(conjuncts: &[Expr]) -> Option<Expr> {
    Expr::conjunction(conjuncts.iter().cloned())
}

/// Check if downstream requires non-junction variables from the var-length leg.
fn is_multiplicity_downstream_varlen(
    var_leg: &PathPattern,
    junction_var: &SmallName,
    conjuncts: &[Expr],
    projection: Option<&SinkProjection<'_>>,
    reduce: Option<&MatchReduce<'_>>,
) -> bool {
    if var_leg.has_path_name() {
        return false;
    }
    let internal: HashSet<String> = path_pattern_vars(var_leg)
        .filter(|v| *v != junction_var)
        .map(|v| v.to_string())
        .collect();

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

struct VarlenProbeSink<'a, 'c, 'cap, 'tail> {
    junction_var: &'a SmallName,
    semi_mask: &'a SemiMask,
    disjoint_rels: bool,
    multiplicity_only: bool,
    counts: &'a IdMap<NodeId, u64>,
    by_key: &'a IdMap<NodeId, Vec<(Row, UsedSet)>>,
    tail: MatchTail<'tail>,
    cap: Option<&'c mut MatchCap<'cap>>,
    out: &'a mut Vec<Row>,
    out_charge: &'a mut crate::overlay::RetainedTotal,
}

impl BindingSink for VarlenProbeSink<'_, '_, '_, '_> {
    fn offer(&mut self, graph: &ExecGraph<'_>, fixed_row: Row, used: &UsedRels) -> Result<()> {
        let c_id = row_node_id(&fixed_row, self.junction_var);
        if !self.semi_mask.contains(c_id) {
            return Ok(());
        }

        if self.multiplicity_only {
            if let Some(&count) = self.counts.get(&c_id) {
                for _ in 0..count {
                    if let Some(finished) =
                        self.tail
                            .finish_row(graph, fixed_row.clone(), self.cap.as_deref_mut())?
                    {
                        self.out_charge.add_row(graph, finished.values())?;
                        self.out.push(finished);
                        if self.cap.as_ref().is_some_and(|c| c.full()) {
                            return Ok(());
                        }
                    }
                }
            }
        } else if let Some(matching_var_rows) = self.by_key.get(&c_id) {
            for (v_row, v_used) in matching_var_rows {
                if !self.disjoint_rels && !used.is_disjoint(v_used) {
                    continue;
                }
                let mut merged = fixed_row.clone();
                for (k, v) in v_row.iter() {
                    if !merged.contains_key(k) {
                        merged.insert(k.to_string(), v.clone());
                    }
                }
                if let Some(finished) =
                    self.tail
                        .finish_row(graph, merged, self.cap.as_deref_mut())?
                {
                    self.out_charge.add_row(graph, finished.values())?;
                    self.out.push(finished);
                    if self.cap.as_ref().is_some_and(|c| c.full()) {
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }

    fn halted(&self) -> bool {
        self.cap.as_ref().is_some_and(|cap| cap.full())
    }
}

/// Attempt to engage junction-split HashJoin + SemiMask over var-length/NFA leg.
pub(crate) fn try_junction_split_hash_join(
    ctx: ExecCtx<'_>,
    rows: &[Row],
    clause: MatchClauseInputs<'_>,
    cap: Option<&mut MatchCap<'_>>,
    projection: Option<&SinkProjection<'_>>,
    reduce: Option<&MatchReduce<'_>>,
) -> Result<Option<Vec<Row>>> {
    let MatchClauseInputs {
        optional,
        match_mode,
        patterns,
        where_clause,
    } = clause;

    if optional || patterns.len() != 1 || rows.is_empty() {
        return Ok(None);
    }
    if match_mode == MatchMode::RepeatableElements {
        return Ok(None);
    }

    #[cfg(test)]
    if super::HASH_JOIN_DISABLED.with(std::cell::Cell::get) {
        return Ok(None);
    }

    let pattern = &patterns[0];
    if let Some(w) = where_clause {
        let pat_vars: HashSet<String> = path_pattern_vars(pattern).map(|v| v.to_string()).collect();
        if !relate_ir::all_vars_satisfy(w, |v| pat_vars.contains(v)) {
            return Ok(None);
        }
    }

    let Some(split) = detect_junction_split(pattern) else {
        return Ok(None);
    };

    let j = split.index;
    let fixed_on_left = split.fixed_on_left;
    let junction_var = split.junction_var;

    let mut fixed_leg = pattern.clone();
    let mut var_leg = pattern.clone();
    fixed_leg.variable = None;
    fixed_leg.subpath_variable = None;
    var_leg.variable = None;
    var_leg.subpath_variable = None;

    if fixed_on_left {
        fixed_leg.nodes = pattern.nodes[0..=j].to_vec();
        fixed_leg.rels = pattern.rels[0..j].to_vec();
        var_leg.nodes = pattern.nodes[j..].to_vec();
        var_leg.rels = pattern.rels[j..].to_vec();
        if !pattern.elements.is_empty() {
            fixed_leg.elements.truncate(2 * j + 1);
            var_leg.elements.drain(0..2 * j);
        }
    } else {
        fixed_leg.nodes = pattern.nodes[j..].to_vec();
        fixed_leg.rels = pattern.rels[j..].to_vec();
        var_leg.nodes = pattern.nodes[0..=j].to_vec();
        var_leg.rels = pattern.rels[0..j].to_vec();
        if !pattern.elements.is_empty() {
            var_leg.elements.truncate(2 * j + 1);
            fixed_leg.elements.drain(0..2 * j);
        }
    }

    let fixed_vars: HashSet<String> = path_pattern_vars(&fixed_leg)
        .filter(|v| *v != junction_var)
        .map(|v| v.to_string())
        .collect();
    let var_vars: HashSet<String> = path_pattern_vars(&var_leg)
        .filter(|v| *v != junction_var)
        .map(|v| v.to_string())
        .collect();

    let conjuncts = where_clause.map(flatten_and_owned).unwrap_or_default();

    // Soundness guard: var_leg predicates must not reference variables from fixed_leg (except junction_var).
    for c in &conjuncts {
        if expr_references_any(c, &var_vars) && expr_references_any(c, &fixed_vars) {
            return Ok(None);
        }
    }

    // Check if input rows bind any variable internal to var_leg or fixed_leg.
    for r in rows {
        for v in &var_vars {
            if r.get_name(&SmallName::from(v.as_str())).is_some() {
                return Ok(None);
            }
        }
    }

    #[cfg(test)]
    let forced = super::HASH_JOIN_FORCED.with(std::cell::Cell::get);
    #[cfg(not(test))]
    let forced = false;

    // Engagement condition: sufficient rows, or forced test
    if !forced && rows.len() < min_side_rows() {
        return Ok(None);
    }

    // Partition conjuncts into var-leg and fixed-leg conjuncts.
    let var_conjuncts: Vec<Expr> = conjuncts
        .iter()
        .filter(|c| !expr_references_any(c, &fixed_vars))
        .cloned()
        .collect();
    let fixed_conjuncts: Vec<Expr> = conjuncts
        .iter()
        .filter(|c| !expr_references_any(c, &var_vars))
        .cloned()
        .collect();

    let var_where = combine_and(&var_conjuncts);
    let fixed_where = combine_and(&fixed_conjuncts);

    let disjoint_rels = legs_rel_types_disjoint(&fixed_leg, &var_leg);
    let multiplicity_only = disjoint_rels
        && is_multiplicity_downstream_varlen(
            &var_leg,
            junction_var,
            &conjuncts,
            projection,
            reduce,
        );

    // Decline early if fixed_leg is not Classic, avoiding wasted var_leg evaluation.
    let fixed_filters = PathFilters::resolve(ctx.graph, &fixed_leg, match_mode);
    let PathFilters::Classic { rels, plans } = &fixed_filters else {
        return Ok(None);
    };

    // Evaluate var_leg once into BuildTable keyed on junction_var.
    let var_filters = PathFilters::resolve(ctx.graph, &var_leg, match_mode);
    let var_patterns = [var_leg.clone()];
    let var_scope = match_scope(ctx.graph, &Row::new(), &var_patterns);
    let var_conjuncts_owned = var_where
        .as_ref()
        .map(flatten_and_owned)
        .unwrap_or_default();
    let var_residual = Residual {
        conjuncts: &var_conjuncts_owned,
        scope: &var_scope,
    };
    let var_rows = match_one_path(
        ctx,
        &var_leg,
        &var_filters,
        Row::new(),
        UsedSet::default(),
        match_mode,
        &var_residual,
        None,
        MatchTail::Carry,
    )?;

    if var_rows.is_empty() {
        count_hash_join(crate::metrics::HashJoinCounters {
            build_rows: 0,
            probe_rows: rows.len() as u64,
            semi_mask_rejected: 0,
        });
        return Ok(Some(Vec::new()));
    }

    #[cfg(test)]
    super::HASH_JOIN_ENGAGED.with(|c| c.set(c.get() + 1));

    let mut counts: IdMap<NodeId, u64> = IdMap::default();
    let mut by_key: IdMap<NodeId, Vec<(Row, UsedSet)>> = IdMap::default();
    let mut charge = ctx.graph.retain_bytes(0)?;

    for (r, u) in var_rows {
        let node_id = row_node_id(&r, junction_var);
        if multiplicity_only {
            let existed = counts.contains_key(&node_id);
            *counts.entry(node_id).or_default() += 1;
            if !existed {
                charge.add_bytes(ctx.graph, crate::workspace::map_entries_bytes(1))?;
            }
        } else {
            charge.add_row(ctx.graph, r.values())?;
            let existed = by_key.contains_key(&node_id);
            by_key.entry(node_id).or_default().push((r, u));
            if !existed {
                charge.add_bytes(ctx.graph, crate::workspace::map_entries_bytes(1))?;
            }
        }
    }

    let ids: Vec<NodeId> = if multiplicity_only {
        counts.keys().copied().collect()
    } else {
        by_key.keys().copied().collect()
    };
    let semi_mask = Rc::new(SemiMask::from_rows(&ids, |id| **id)?);

    // Stream fixed_leg with SemiMask filtering junction_var directly into VarlenProbeSink.
    let fixed_patterns = [fixed_leg.clone()];
    let fixed_scope = match_scope(ctx.graph, &Row::new(), &fixed_patterns);
    let fixed_conjuncts_owned = fixed_where
        .as_ref()
        .map(flatten_and_owned)
        .unwrap_or_default();
    let fixed_residual = Residual {
        conjuncts: &fixed_conjuncts_owned,
        scope: &fixed_scope,
    };

    let tail = MatchTail::Finish { reduce };
    let mut out = Vec::new();
    let mut out_charge = ctx.graph.retain_bytes(0)?;

    let mut sink = VarlenProbeSink {
        junction_var,
        semi_mask: &semi_mask,
        disjoint_rels,
        multiplicity_only,
        counts: &counts,
        by_key: &by_key,
        tail,
        cap,
        out: &mut out,
        out_charge: &mut out_charge,
    };

    for row in rows {
        ctx.graph.cancel_tick()?;
        if sink.halted() {
            break;
        }
        match_resolved_path(
            ctx,
            &fixed_leg,
            rels,
            plans,
            &fixed_residual,
            row.clone(),
            UsedSet::default(),
            &mut sink,
        )?;
    }

    count_hash_join(crate::metrics::HashJoinCounters {
        build_rows: if multiplicity_only {
            counts.len() as u64
        } else {
            by_key.len() as u64
        },
        probe_rows: rows.len() as u64,
        semi_mask_rejected: semi_mask.rejected(),
    });

    Ok(Some(out))
}
