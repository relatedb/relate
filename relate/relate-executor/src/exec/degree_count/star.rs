//! General N-arm star and optional-star `O(V)` degree-product folding
//! (ADR-0739 follow-up: `LSQB Q4` & `Q7`).
//!
//! Invoked directly from [`crate::exec::morsel_pipeline::try_fold_morsel_count`]
//! — zero new top-level rungs in `match_folds.rs`.

use std::collections::{BTreeMap, HashSet};

use relate_core::{NodeId, Result};
use relate_ir::{
    classify_aggregate, single_var_of, AggregateKind, Clause, Direction, Expr, MatchMode,
    NodePattern, PathPattern, Projection, RelPattern,
};
use relate_names::SmallName;

use crate::ctx::ExecCtx;
use crate::exec::agg_fold::FoldedReturn;
use crate::exec::kernels::matcher;
use crate::exec::kernels::program::{compile_node, NodeTarget, Prog};
use crate::exec::kernels::{count_fold_tail_consuming, kernels_stood_down, scan_segment};
use crate::exec::match_folds::FoldCtx;
use crate::exec::pushdown::{flatten_and_owned, match_scope, Residual};
use crate::exec::{record_walk_start, WalkTallies};
use crate::metrics::WalkStart;
use crate::overlay::ExecGraph;

use super::{filter_nodes_batched, ProvenHop};

/// One raw 1-hop star arm radiating outward from the hub node.
struct RawArm<'a> {
    rel: &'a RelPattern,
    dir_from_hub: Direction,
    leaf: &'a NodePattern,
}

/// Proven N-arm star + optional-star degree-product plan.
pub(crate) struct StarDegreePlan {
    req_arms: Vec<ProvenHop>,
    opt_groups: Vec<Vec<ProvenHop>>,
}

impl StarDegreePlan {
    /// Evaluate the `O(V)` degree-product fold over `hub_candidates`,
    /// returning `Ok(Some(total))` when the consistency proof stayed valid
    /// and arithmetic did not overflow `u128`, or `Ok(None)` to fall back.
    pub(crate) fn run(
        &self,
        ctx: ExecCtx<'_>,
        hub_target: &NodeTarget<'_>,
        hub_candidates: &[NodeId],
    ) -> Result<Option<u128>> {
        let graph = ctx.graph;
        let _retained = graph.retain_bytes(
            u64::try_from(std::mem::size_of_val(hub_candidates))
                .expect("a heap byte count fits u64 on every supported target"),
        )?;
        let tallies = WalkTallies::default();
        let mut total: u128 = 0;
        let mut overflowed = false;

        filter_nodes_batched(ctx, hub_target, hub_candidates, |h| {
            if overflowed {
                return Ok(());
            }
            let mut req_prod: u128 = 1;
            for arm in &self.req_arms {
                let deg = arm.degree(graph, h, &tallies);
                if deg == 0 {
                    return Ok(());
                }
                match req_prod.checked_mul(u128::from(deg)) {
                    Some(p) => req_prod = p,
                    None => {
                        overflowed = true;
                        return Ok(());
                    }
                }
            }

            let mut row_prod = req_prod;
            for group in &self.opt_groups {
                let mut group_prod: u128 = 1;
                for arm in group {
                    let deg = arm.degree(graph, h, &tallies);
                    if deg == 0 {
                        group_prod = 0;
                        break;
                    }
                    match group_prod.checked_mul(u128::from(deg)) {
                        Some(p) => group_prod = p,
                        None => {
                            overflowed = true;
                            return Ok(());
                        }
                    }
                }
                match row_prod.checked_mul(group_prod.max(1)) {
                    Some(p) => row_prod = p,
                    None => {
                        overflowed = true;
                        return Ok(());
                    }
                }
            }

            match total.checked_add(row_prod) {
                Some(t) => total = t,
                None => overflowed = true,
            }
            Ok(())
        })?;

        if overflowed || !self.is_still_valid(graph) {
            return Ok(None);
        }
        Ok(Some(total))
    }

    #[inline]
    fn is_still_valid(&self, graph: &ExecGraph<'_>) -> bool {
        self.req_arms[0].is_still_valid(graph)
    }
}

/// Parse a terminal `RETURN` clause accepting `count(*)` or `count(var)`.
fn parse_star_return(clause: Option<&Clause>) -> Option<(&Projection, Option<&SmallName>)> {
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
        Expr::CountStar => Some((item, None)),
        Expr::Function {
            name,
            distinct: false,
            args,
        } if name.with_str(classify_aggregate) == Some(AggregateKind::Count) => {
            let [Expr::Variable(var)] = args.as_slice() else {
                return None;
            };
            Some((item, Some(var)))
        }
        _ => None,
    }
}

/// Whether `p` is a plain 1-hop or 2-hop pattern eligible for star decomposition.
fn is_plain_star_pattern(p: &PathPattern) -> bool {
    !p.needs_gpm()
        && !p.is_shortest_path_function
        && !p.has_path_name()
        && ((p.rels.len() == 1 && p.nodes.len() == 2) || (p.rels.len() == 2 && p.nodes.len() == 3))
}

/// Identify the single hub variable shared by all patterns across the required
/// `MATCH` and every `OPTIONAL MATCH`. Returns `Some(None)` only for a single
/// 2-hop pattern whose middle node is anonymous; returns `None` if no unique
/// shared hub exists.
fn resolve_hub_var<'a>(
    req_patterns: &'a [PathPattern],
    opt_clauses: &[&'a [PathPattern]],
) -> Option<Option<&'a SmallName>> {
    if req_patterns.is_empty() {
        return None;
    }
    let total_patterns = req_patterns.len() + opt_clauses.iter().map(|c| c.len()).sum::<usize>();
    let all_patterns = req_patterns
        .iter()
        .chain(opt_clauses.iter().flat_map(|c| c.iter()));
    for p in all_patterns.clone() {
        if !is_plain_star_pattern(p) {
            return None;
        }
    }
    if total_patterns == 1 {
        let p = &req_patterns[0];
        if p.rels.len() != 2 {
            return None;
        }
        return Some(p.nodes[1].variable.as_ref());
    }

    let mut candidates: Option<Vec<&'a SmallName>> = None;
    for p in all_patterns {
        let mut pat_vars: Vec<&'a SmallName> = Vec::with_capacity(2);
        if p.rels.len() == 2 {
            let mid = p.nodes[1].variable.as_ref()?;
            pat_vars.push(mid);
        } else {
            if let Some(v) = p.nodes[0].variable.as_ref() {
                pat_vars.push(v);
            }
            if let Some(v) = p.nodes[1].variable.as_ref() {
                if !pat_vars.contains(&v) {
                    pat_vars.push(v);
                }
            }
        }
        if pat_vars.is_empty() {
            return None;
        }
        match &mut candidates {
            None => candidates = Some(pat_vars),
            Some(acc) => {
                acc.retain(|v| pat_vars.contains(v));
                if acc.is_empty() {
                    return None;
                }
            }
        }
    }
    let acc = candidates?;
    if acc.len() != 1 {
        return None;
    }
    Some(Some(acc[0]))
}

/// Decompose one clause's patterns into `(hub_occurrences, arms)` radiating
/// from `hub_var`.
fn decompose_clause<'a>(
    patterns: &'a [PathPattern],
    hub_var: Option<&'a SmallName>,
) -> Option<(Vec<&'a NodePattern>, Vec<RawArm<'a>>)> {
    let mut hubs = Vec::with_capacity(patterns.len());
    let mut arms = Vec::with_capacity(patterns.len() * 2);
    for p in patterns {
        if p.rels.len() == 2 {
            if p.nodes[1].variable.as_ref() != hub_var {
                return None;
            }
            if hub_var.is_some()
                && (p.nodes[0].variable.as_ref() == hub_var
                    || p.nodes[2].variable.as_ref() == hub_var)
            {
                return None;
            }
            hubs.push(&p.nodes[1]);
            arms.push(RawArm {
                rel: &p.rels[0],
                dir_from_hub: p.rels[0].direction.flip(),
                leaf: &p.nodes[0],
            });
            arms.push(RawArm {
                rel: &p.rels[1],
                dir_from_hub: p.rels[1].direction,
                leaf: &p.nodes[2],
            });
        } else {
            let hv = hub_var?;
            let at_0 = p.nodes[0].variable.as_ref() == Some(hv);
            let at_1 = p.nodes[1].variable.as_ref() == Some(hv);
            if !(at_0 ^ at_1) {
                return None;
            }
            if at_0 {
                hubs.push(&p.nodes[0]);
                arms.push(RawArm {
                    rel: &p.rels[0],
                    dir_from_hub: p.rels[0].direction,
                    leaf: &p.nodes[1],
                });
            } else {
                hubs.push(&p.nodes[1]);
                arms.push(RawArm {
                    rel: &p.rels[0],
                    dir_from_hub: p.rels[0].direction.flip(),
                    leaf: &p.nodes[0],
                });
            }
        }
    }
    Some((hubs, arms))
}

/// Validate a clause's raw arms: plain fixed-hop rels with complete type
/// filters, distinct unfiltered leaves, and non-repeating rel variables.
fn validate_arms<'a>(
    arms: &[RawArm<'a>],
    seen_node_vars: &mut HashSet<&'a SmallName>,
    all_rel_vars: &mut HashSet<&'a SmallName>,
    mut record_req: Option<&mut HashSet<&'a SmallName>>,
) -> bool {
    for arm in arms {
        if !matcher::rel_plain(arm.rel)
            || !arm.rel.is_single_fixed_hop()
            || !arm.rel.types_are_complete_filter()
        {
            return false;
        }
        if arm.leaf.properties.is_some()
            || arm.leaf.where_clause.is_some()
            || !arm.leaf.labels_serve_by_name()
        {
            return false;
        }
        if let Some(v) = arm.leaf.variable.as_ref() {
            if !seen_node_vars.insert(v) {
                return false;
            }
            if let Some(req) = record_req.as_mut() {
                req.insert(v);
            }
        }
        if let Some(rv) = arm.rel.variable.as_ref() {
            if !all_rel_vars.insert(rv) {
                return false;
            }
            if let Some(req) = record_req.as_mut() {
                req.insert(rv);
            }
        }
    }
    true
}

/// Whether every arm in `arms` has pairwise disjoint `type_ids`.
fn arms_have_disjoint_types(arms: &[ProvenHop]) -> bool {
    let mut seen: HashSet<u32> = HashSet::new();
    for arm in arms {
        for &tid in &arm.type_ids {
            if !seen.insert(tid) {
                return false;
            }
        }
    }
    true
}

/// Prove all arms in one clause and sort them by ascending total rel-type
/// count so 0-degree short-circuiting hits the sparsest arm first.
fn prove_clause_arms(exec: ExecCtx<'_>, arms: &[RawArm<'_>]) -> Option<Vec<ProvenHop>> {
    let mut proven = Vec::with_capacity(arms.len());
    for arm in arms {
        let bare_leaf = NodeTarget {
            pattern: arm.leaf,
            prog: Prog::Bare,
            bytecode: None,
        };
        proven.push(ProvenHop::prove(
            exec,
            arm.rel,
            arm.dir_from_hub,
            &bare_leaf,
        )?);
    }
    if !arms_have_disjoint_types(&proven) {
        return None;
    }
    proven.sort_by_key(|arm| {
        arm.type_ids
            .iter()
            .map(|&tid| exec.graph.base().pattern_rel_type_rows_by_id(tid))
            .sum::<u64>()
    });
    Some(proven)
}

/// Attempt to answer a star or optional-star `MATCH ... [OPTIONAL MATCH ...]
/// RETURN count(*|req_var)` query in `O(V)` via degree-product folding.
pub(crate) fn try_fold_star_degree_count(ctx: &FoldCtx<'_>) -> Result<Option<FoldedReturn>> {
    let Some(Clause::Match {
        optional: false,
        match_mode: MatchMode::DifferentRelationships,
        patterns: req_patterns,
        where_clause,
        search: None,
        ..
    }) = ctx.clauses.first()
    else {
        return Ok(None);
    };
    let [entering] = ctx.rows else {
        return Ok(None);
    };
    if !entering.is_empty() || kernels_stood_down(ctx.graph.base()) {
        return Ok(None);
    }

    let mut opt_clauses: Vec<&[PathPattern]> = Vec::new();
    for clause in &ctx.clauses[1..] {
        match clause {
            Clause::Match {
                optional: true,
                match_mode: MatchMode::DifferentRelationships,
                patterns,
                where_clause: None,
                search: None,
                ..
            } if !patterns.is_empty() => opt_clauses.push(patterns.as_slice()),
            _ => break,
        }
    }
    let ret_idx = 1 + opt_clauses.len();
    if ret_idx + 1 != ctx.clauses.len() {
        return Ok(None);
    }
    let Some((item, counted_var)) = parse_star_return(ctx.clauses.get(ret_idx)) else {
        return Ok(None);
    };

    let Some(hub_var) = resolve_hub_var(req_patterns, &opt_clauses) else {
        return Ok(None);
    };

    let Some((req_hubs, req_raw_arms)) = decompose_clause(req_patterns, hub_var) else {
        return Ok(None);
    };
    if req_raw_arms.is_empty() {
        return Ok(None);
    }

    let mut opt_hubs: Vec<&NodePattern> = Vec::new();
    let mut opt_raw_groups: Vec<Vec<RawArm<'_>>> = Vec::with_capacity(opt_clauses.len());
    let mut total_opt_arms: usize = 0;
    for opt_pats in &opt_clauses {
        let Some((hubs, arms)) = decompose_clause(opt_pats, hub_var) else {
            return Ok(None);
        };
        if arms.is_empty() {
            return Ok(None);
        }
        total_opt_arms += arms.len();
        opt_hubs.extend(hubs);
        opt_raw_groups.push(arms);
    }
    if req_raw_arms.len() + total_opt_arms < 2 {
        return Ok(None);
    }

    let mut seen_node_vars: HashSet<&SmallName> = HashSet::new();
    let mut req_bound_vars: HashSet<&SmallName> = HashSet::new();
    let mut all_rel_vars: HashSet<&SmallName> = HashSet::new();
    if let Some(hv) = hub_var {
        seen_node_vars.insert(hv);
        req_bound_vars.insert(hv);
    }
    if !validate_arms(
        &req_raw_arms,
        &mut seen_node_vars,
        &mut all_rel_vars,
        Some(&mut req_bound_vars),
    ) {
        return Ok(None);
    }
    for group in &opt_raw_groups {
        if !validate_arms(group, &mut seen_node_vars, &mut all_rel_vars, None) {
            return Ok(None);
        }
    }
    if all_rel_vars.iter().any(|rv| seen_node_vars.contains(rv)) {
        return Ok(None);
    }
    if let Some(var) = counted_var {
        if !req_bound_vars.contains(var) {
            return Ok(None);
        }
    }

    let mut merged_hub = req_hubs[0].clone();
    for occ in &req_hubs[1..] {
        let Some(next) = matcher::merge_nodes(&merged_hub, occ) else {
            return Ok(None);
        };
        merged_hub = next;
    }
    if !merged_hub.labels_serve_by_name() {
        return Ok(None);
    }
    let Some(req_hub_labels) = merged_hub.conjunction_names() else {
        return Ok(None);
    };
    for opt_hub in &opt_hubs {
        if opt_hub.properties.is_some()
            || opt_hub.where_clause.is_some()
            || !opt_hub.labels_serve_by_name()
        {
            return Ok(None);
        }
        let Some(opt_labels) = opt_hub.conjunction_names() else {
            return Ok(None);
        };
        if !opt_labels.iter().all(|l| req_hub_labels.contains(l)) {
            return Ok(None);
        }
    }

    let conjuncts = where_clause
        .as_ref()
        .map(flatten_and_owned)
        .unwrap_or_default();
    let mut grouped: BTreeMap<SmallName, Vec<&Expr>> = BTreeMap::new();
    if !conjuncts.is_empty() {
        let Some(hv) = hub_var else {
            return Ok(None);
        };
        for c in &conjuncts {
            if single_var_of(c).as_ref() != Some(hv) {
                return Ok(None);
            }
        }
        grouped.insert(hv.clone(), conjuncts.iter().collect());
    }
    let Some(hub_target) = compile_node(&merged_hub, &grouped) else {
        return Ok(None);
    };

    let exec = ExecCtx::new(ctx.graph, ctx.params);
    let Some(req_arms) = prove_clause_arms(exec, &req_raw_arms) else {
        return Ok(None);
    };
    let epoch = req_arms[0].write_epoch;
    if req_arms.iter().any(|arm| arm.write_epoch != epoch) {
        return Ok(None);
    }

    let mut opt_groups = Vec::with_capacity(opt_raw_groups.len());
    for raw_group in &opt_raw_groups {
        let Some(proven_group) = prove_clause_arms(exec, raw_group) else {
            return Ok(None);
        };
        if proven_group.iter().any(|arm| arm.write_epoch != epoch) {
            return Ok(None);
        }
        opt_groups.push(proven_group);
    }

    let plan = StarDegreePlan {
        req_arms,
        opt_groups,
    };
    let scope = match_scope(exec.graph, entering, req_patterns);
    let residual = Residual {
        conjuncts: &conjuncts,
        scope: &scope,
    };
    let hub_candidates = scan_segment(exec, &hub_target, &residual)?;
    let Some(total) = plan.run(exec, &hub_target, &hub_candidates)? else {
        return Ok(None);
    };

    let Some(folded) = count_fold_tail_consuming(exec.graph, total, item, opt_clauses.len() + 1)
    else {
        return Ok(None);
    };
    #[cfg(test)]
    crate::exec::kernels::kernel_engaged();
    record_walk_start(WalkStart::seed_side_forward());
    Ok(Some(folded))
}
