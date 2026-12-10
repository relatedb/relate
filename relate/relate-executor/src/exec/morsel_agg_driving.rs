//! Driving-table start-node batching and index-seek resolution for `morsel_agg`
//! (REL8-2223).
//!
//! Enables multi-row driving tables (`WITH u MATCH (u)-...` and
//! `UNWIND $ids AS id MATCH (u:Label {key: id})-...`) to batch their resolved
//! start nodes into a single [`CandidateStream::Ids`] and execute through the
//! same composable [`MorselAggDegreePlan`] and parallel `morsel_agg` pipeline
//! that single-row clauses use.

use std::collections::{BTreeMap, HashSet};
use std::mem::size_of;

use relate_core::tokens::WorkspaceCharge;
use relate_core::{NodeId, Result, Value};
use relate_ir::{var_prop_named, BinaryOp, Expr, NodePattern, PathPattern};
use relate_names::{NamedToken, SmallName};

use crate::ctx::ExecCtx;
use crate::eval::{eval, expr_vars, ValueScope};
use crate::overlay::ExecGraph;
use crate::pattern_walk::{node_candidates, CandidateStream};
use crate::row::Row;

use super::degree_count::MorselAggDegreePlan;
use super::kernels::matcher::Chain;
use super::morsel_agg::{extract_bound_nodes, AggregateSink};
use super::morsel_agg_types::AggSpec;
use super::morsel_pipeline::PipelineRunner;
use super::pushdown::{flatten_and_owned, Residual};

/// A pattern whose start node carries driving-row-dependent equality
/// predicates (e.g. `{ID: id}` or `WHERE u.ID = id`), split so the remaining
/// chain compiles once against `ValueScope` while each driving row resolves its
/// start node(s) via the canonical candidate funnel (`node_candidates`).
pub(super) struct DrivingStartSplit {
    pub(super) stripped_path: PathPattern,
    pub(super) stripped_conjuncts: Vec<Expr>,
    pub(super) driving_eqs: Vec<(NamedToken, Expr)>,
}

fn collect_pattern_vars(path: &PathPattern) -> HashSet<String> {
    let mut vars = HashSet::new();
    for node in &path.nodes {
        if let Some(var) = &node.variable {
            var.with_str(|s| {
                vars.insert(s.to_owned());
            });
        }
    }
    for rel in &path.rels {
        if let Some(var) = &rel.variable {
            var.with_str(|s| {
                vars.insert(s.to_owned());
            });
        }
    }
    vars
}

fn expr_depends_only_on_outer(
    expr: &Expr,
    value_scope: ValueScope<'_>,
    pattern_vars: &HashSet<String>,
) -> bool {
    if value_scope.bound_invariant(expr) {
        return false;
    }
    let mut vars = HashSet::new();
    expr_vars(expr, &mut vars);
    !vars.is_empty() && vars.iter().all(|v| !pattern_vars.contains(v))
}

fn driving_eq_from_conjunct(
    conjunct: &Expr,
    start_var: &SmallName,
    value_scope: ValueScope<'_>,
    pattern_vars: &HashSet<String>,
) -> Option<(NamedToken, Expr)> {
    let Expr::Binary {
        op: BinaryOp::Eq,
        left,
        right,
    } = conjunct
    else {
        return None;
    };
    if let Some((v, key)) = var_prop_named(left) {
        if v == start_var && expr_depends_only_on_outer(right, value_scope, pattern_vars) {
            return Some((key, (**right).clone()));
        }
    }
    if let Some((v, key)) = var_prop_named(right) {
        if v == start_var && expr_depends_only_on_outer(left, value_scope, pattern_vars) {
            return Some((key, (**left).clone()));
        }
    }
    None
}

/// If `path.nodes[0]` is unbound in `rows` and carries driving-row-dependent
/// equality predicates (inline `{k: expr}` or `WHERE u.k = expr`), split those
/// predicates out so the remaining chain can compile against `value_scope`.
pub(super) fn split_driving_start_eqs(
    path: &PathPattern,
    conjuncts: &[Expr],
    value_scope: ValueScope<'_>,
    rows: &[Row],
) -> Option<DrivingStartSplit> {
    let first_row = rows.first()?;
    let start = path.nodes.first()?;
    if start
        .variable
        .as_ref()
        .is_some_and(|v| v.with_str(|s| first_row.contains_key(s)))
    {
        return None;
    }

    let pattern_vars = collect_pattern_vars(path);
    let mut driving_eqs: Vec<(NamedToken, Expr)> = Vec::new();
    let mut stripped_path = path.clone();

    if let Some(Expr::Map(entries)) = start.properties.as_ref() {
        let mut kept_entries = Vec::with_capacity(entries.len());
        let mut kept_keys = Vec::with_capacity(start.prop_keys.len());
        for (idx, (key, val)) in entries.iter().enumerate() {
            if expr_depends_only_on_outer(val, value_scope, &pattern_vars) {
                let token = start
                    .prop_keys
                    .get(idx)
                    .cloned()
                    .unwrap_or_else(|| relate_names::unresolved(SmallName::from(key.as_str())));
                driving_eqs.push((token, val.clone()));
            } else {
                kept_entries.push((key.clone(), val.clone()));
                if let Some(tok) = start.prop_keys.get(idx) {
                    kept_keys.push(tok.clone());
                }
            }
        }
        if !driving_eqs.is_empty() {
            stripped_path.nodes[0].properties = if kept_entries.is_empty() {
                None
            } else {
                Some(Expr::Map(kept_entries))
            };
            stripped_path.nodes[0].prop_keys = kept_keys;
        }
    }

    if let Some(start_var) = start.variable.as_ref() {
        if let Some(inline_where) = start.where_clause.as_ref() {
            let inline_conjuncts = flatten_and_owned(inline_where);
            let mut kept_inline = Vec::with_capacity(inline_conjuncts.len());
            for c in inline_conjuncts {
                if let Some(eq) =
                    driving_eq_from_conjunct(&c, start_var, value_scope, &pattern_vars)
                {
                    driving_eqs.push(eq);
                } else {
                    kept_inline.push(c);
                }
            }
            stripped_path.nodes[0].where_clause =
                kept_inline.into_iter().reduce(|a, b| Expr::Binary {
                    op: BinaryOp::And,
                    left: Box::new(a),
                    right: Box::new(b),
                });
        }
    }

    let mut stripped_conjuncts = Vec::with_capacity(conjuncts.len());
    for c in conjuncts {
        if let Some(start_var) = start.variable.as_ref() {
            if let Some(eq) = driving_eq_from_conjunct(c, start_var, value_scope, &pattern_vars) {
                driving_eqs.push(eq);
                continue;
            }
        }
        stripped_conjuncts.push(c.clone());
    }

    if driving_eqs.is_empty() {
        return None;
    }

    Some(DrivingStartSplit {
        stripped_path,
        stripped_conjuncts,
        driving_eqs,
    })
}

/// Resolve start-node `NodeId`s for every driving row using the canonical
/// candidate funnel (`node_candidates`, picking any matching index seek) and
/// verify the split driving-row property equalities.
pub(super) fn resolve_driving_starts(
    graph: &ExecGraph<'_>,
    original_start: &NodePattern,
    original_conjuncts: &[Expr],
    driving_eqs: &[(NamedToken, Expr)],
    rows: &[Row],
    params: &BTreeMap<String, Value>,
) -> Result<(Vec<NodeId>, WorkspaceCharge)> {
    let mut starts = Vec::new();
    let mut charge = WorkspaceCharge::retain_with(|| 0)?;
    let mut want_vals = Vec::with_capacity(driving_eqs.len());

    for row in rows {
        graph.cancel_tick()?;
        want_vals.clear();
        let mut any_null = false;
        for (_, expr) in driving_eqs {
            let val = eval(graph, row, expr, params)?;
            if val.is_null() {
                any_null = true;
            }
            want_vals.push(val);
        }
        if any_null {
            continue;
        }
        let candidates = node_candidates(graph, original_start, row, params, original_conjuncts)?;
        for nid in candidates {
            let matches_all = driving_eqs.iter().zip(&want_vals).all(|((key, _), want)| {
                let actual = graph.node_prop_resolved(nid, key).unwrap_or(Value::Null);
                matches!(actual.cypher_eq(want), Value::Bool(true))
            });
            if matches_all {
                starts.push(nid);
            }
        }
        charge.resize_with(|| (starts.len() * size_of::<NodeId>()) as u64)?;
    }

    Ok((starts, charge))
}

/// If every valid driving row binds ONLY `slot 0` (the start node), collect
/// all bound start `NodeId`s into a single batched vector (preserving
/// multiplicity). Returns `Ok(None)` if any row binds a non-start slot or
/// leaves `slot 0` unbound.
pub(super) fn collect_slot0_bound_starts(
    chain: &Chain<'_>,
    rows: &[Row],
    nslots: usize,
) -> Result<Option<(Vec<NodeId>, WorkspaceCharge)>> {
    let mut starts = Vec::with_capacity(rows.len());
    let charge = WorkspaceCharge::retain_with(|| (rows.len() * size_of::<NodeId>()) as u64)?;
    for row in rows {
        let Some(bound_nodes) = extract_bound_nodes(chain, row, nslots) else {
            continue;
        };
        let Some(start_id) = bound_nodes[0] else {
            return Ok(None);
        };
        if bound_nodes[1..].iter().any(Option::is_some) {
            return Ok(None);
        }
        starts.push(start_id);
    }
    Ok(Some((starts, charge)))
}

/// Execute a batch of bound start `NodeId`s through the unified
/// `MorselAggDegreePlan` + parallel `morsel_agg` pipeline.
pub(super) fn run_bound_starts<'a>(
    exec_ctx: ExecCtx<'a>,
    chain: &'a Chain<'a>,
    starts: Vec<NodeId>,
    nslots: usize,
    sink: &mut AggregateSink<'a>,
) -> Result<()> {
    if starts.is_empty() {
        return Ok(());
    }
    let can_parallel = sink.agg_specs.iter().all(AggSpec::is_parallel_mergeable);
    let unbound = vec![None; nslots];
    let mut slot0_hint = vec![None; nslots];
    slot0_hint[0] = Some(0);

    let degree_plan = sink
        .agg_specs
        .iter()
        .all(AggSpec::is_pure_count)
        .then(|| MorselAggDegreePlan::prove(exec_ctx, chain, sink, &slot0_hint))
        .flatten();

    let empty_residual = Residual::empty();

    if let Some(plan) = degree_plan {
        let stream = CandidateStream::Ids(starts.clone());
        let valid = super::morsel_agg_parallel::run_morsel_agg_degree_plan_with_stream(
            exec_ctx,
            chain,
            &empty_residual,
            &unbound,
            Some(stream),
            plan,
            can_parallel && super::parallel::can_run_parallel(exec_ctx.graph),
            sink,
        )?;
        if valid {
            return Ok(());
        }
        let key_specs = sink.key_specs.clone();
        let agg_specs = sink.agg_specs.clone();
        *sink = AggregateSink::new(
            exec_ctx.graph,
            chain,
            exec_ctx.params,
            key_specs,
            agg_specs,
            nslots,
        )?;
    }

    let stream = CandidateStream::Ids(starts);
    let ran_parallel = can_parallel
        && super::morsel_agg_parallel::try_run_morsel_agg_general_parallel_stream(
            exec_ctx, chain, &stream, &unbound, sink,
        )?;
    if !ran_parallel {
        let mut runner = PipelineRunner::new(exec_ctx, chain)?;
        sink.set_bound_nodes(unbound);
        runner.execute_stream(&stream, &chain.start, None, sink)?;
    }
    Ok(())
}
