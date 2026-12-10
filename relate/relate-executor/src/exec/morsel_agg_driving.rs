//! Driving-table start-node batching, index-seek resolution, and unified
//! execution ladder for `morsel_agg` (REL8-2223).
//!
//! Enables both single-row clauses and multi-row driving tables (`WITH u MATCH
//! (u)-...` and `UNWIND $ids AS id MATCH (u:Label {key: id})-...`) to share the
//! one composable `MorselAggDegreePlan` + parallel `morsel_agg` execution ladder.

use std::collections::{BTreeMap, HashSet};
use std::mem::size_of;

use relate_core::tokens::WorkspaceCharge;
use relate_core::{NodeId, Result, Value};
use relate_ir::{
    all_vars_satisfy, orient_side, pattern_anchor_variables, pattern_prop_key, var_prop_named,
    BinaryOp, Expr, NodePattern, PathPattern,
};
use relate_names::{NamedToken, SmallName};

use crate::ctx::ExecCtx;
use crate::eval::{eval, ValueScope};
use crate::overlay::ExecGraph;
use crate::pattern_walk::{node_candidates, CandidateStream};
use crate::props::props_all_match;
use crate::row::Row;
use crate::workspace::buffer_bytes_saturating;

use super::degree_count::MorselAggDegreePlan;
use super::kernels::matcher::Chain;
use super::kernels::{scan_segment, scan_stream};
use super::morsel_agg::{extract_bound_nodes, AggregateSink};
use super::morsel_agg_parallel::{
    open_degree_plan_stream, run_morsel_agg_degree_plan_on_stream, run_morsel_agg_general_on_stream,
};
use super::morsel_agg_types::AggSpec;
use super::morsel_pipeline::PipelineRunner;
use super::pushdown::{flatten_and_owned, match_scope, Residual};

/// A pattern whose start node carries driving-row-dependent equality
/// predicates (e.g. `{ID: id}` or `WHERE u.ID = id`), split so the remaining
/// chain compiles once against `ValueScope` while each driving row resolves its
/// start node(s) via the canonical candidate funnel (`node_candidates`).
pub(super) struct DrivingStartSplit {
    pub(super) stripped_path: PathPattern,
    pub(super) stripped_conjuncts: Vec<Expr>,
    pub(super) driving_eqs: Vec<(NamedToken, Expr)>,
}

fn expr_depends_only_on_outer(
    expr: &Expr,
    value_scope: ValueScope<'_>,
    pattern_vars: &HashSet<String>,
) -> bool {
    if value_scope.bound_invariant(expr) {
        return false;
    }
    let has_any_var = !all_vars_satisfy(expr, |_| false);
    has_any_var && all_vars_satisfy(expr, |v| !pattern_vars.contains(v))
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
    let ((v, key), other) = orient_side(var_prop_named, left, right)?;
    (v == start_var && expr_depends_only_on_outer(other, value_scope, pattern_vars))
        .then(|| (key, other.clone()))
}

fn partition_driving_eqs(
    exprs: impl IntoIterator<Item = Expr>,
    start_var: Option<&SmallName>,
    value_scope: ValueScope<'_>,
    pattern_vars: &HashSet<String>,
) -> (Vec<(NamedToken, Expr)>, Vec<Expr>) {
    let mut driving = Vec::new();
    let mut kept = Vec::new();
    for expr in exprs {
        if let Some(sv) = start_var {
            if let Some(eq) = driving_eq_from_conjunct(&expr, sv, value_scope, pattern_vars) {
                driving.push(eq);
                continue;
            }
        }
        kept.push(expr);
    }
    (driving, kept)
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

    let pattern_vars: HashSet<String> = pattern_anchor_variables(path)
        .into_iter()
        .map(|name| name.with_str(str::to_owned))
        .collect();
    let mut driving_eqs: Vec<(NamedToken, Expr)> = Vec::new();
    let mut stripped_path = path.clone();

    if let Some(Expr::Map(entries)) = start.properties.as_ref() {
        let mut kept_entries = Vec::with_capacity(entries.len());
        let mut kept_keys = Vec::with_capacity(entries.len());
        for (key, val) in entries {
            let token = pattern_prop_key(&start.prop_keys, key.as_str());
            if expr_depends_only_on_outer(val, value_scope, &pattern_vars) {
                driving_eqs.push((token, val.clone()));
            } else {
                kept_entries.push((key.clone(), val.clone()));
                kept_keys.push(token);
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

    if let Some(inline_where) = start.where_clause.as_ref() {
        let (inline_eqs, kept_inline) = partition_driving_eqs(
            flatten_and_owned(inline_where),
            start.variable.as_ref(),
            value_scope,
            &pattern_vars,
        );
        driving_eqs.extend(inline_eqs);
        stripped_path.nodes[0].where_clause = kept_inline.into_iter().reduce(|a, b| Expr::Binary {
            op: BinaryOp::And,
            left: Box::new(a),
            right: Box::new(b),
        });
    }

    let (where_eqs, stripped_conjuncts) = partition_driving_eqs(
        conjuncts.iter().cloned(),
        start.variable.as_ref(),
        value_scope,
        &pattern_vars,
    );
    driving_eqs.extend(where_eqs);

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
/// verify the split driving-row property equalities via [`props_all_match`].
fn resolve_driving_starts(
    graph: &ExecGraph<'_>,
    original_start: &NodePattern,
    original_conjuncts: &[Expr],
    driving_eqs: &[(NamedToken, Expr)],
    rows: &[Row],
    params: &BTreeMap<String, Value>,
) -> Result<(Vec<NodeId>, WorkspaceCharge)> {
    let mut starts = Vec::new();
    let mut charge = WorkspaceCharge::retain_with(|| 0)?;
    let mut want_pairs = Vec::with_capacity(driving_eqs.len());

    'row: for row in rows {
        graph.cancel_tick()?;
        want_pairs.clear();
        for (key, expr) in driving_eqs {
            let val = eval(graph, row, expr, params)?;
            if val.is_null() {
                continue 'row;
            }
            want_pairs.push((key.clone(), val));
        }
        let candidates = node_candidates(graph, original_start, row, params, original_conjuncts)?;
        for nid in candidates {
            if props_all_match(&want_pairs, |key| graph.node_prop_resolved(nid, key)) {
                starts.push(nid);
            }
        }
        charge.resize_with(|| buffer_bytes_saturating(starts.len(), size_of::<NodeId>() as u64))?;
    }

    Ok((starts, charge))
}

/// If every valid driving row binds ONLY `slot 0` (the start node) and the
/// batch reservation fits the workspace pool, collect all bound start `NodeId`s
/// into a single batched vector (preserving multiplicity). Returns `None` if
/// any row binds a non-start slot, leaves `slot 0` unbound, or the optional
/// batch buffer exceeds the workspace pool (falling back to the streaming
/// per-row loop).
fn try_collect_slot0_bound_starts(
    chain: &Chain<'_>,
    rows: &[Row],
) -> Option<(Vec<NodeId>, WorkspaceCharge)> {
    let charge = WorkspaceCharge::retain_with(|| {
        buffer_bytes_saturating(rows.len(), size_of::<NodeId>() as u64)
    })
    .ok()?;
    let mut starts = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(bound_nodes) = extract_bound_nodes(chain, row) else {
            continue;
        };
        let start_id = bound_nodes[0]?;
        if bound_nodes[1..].iter().any(Option::is_some) {
            return None;
        }
        starts.push(start_id);
    }
    Some((starts, charge))
}

/// Unified `morsel_agg` execution ladder: prove `MorselAggDegreePlan` → run
/// degree plan (resetting via `into_specs_and_drop` on concurrent-write
/// invalidation) → run general parallel/serial `PipelineRunner` over the same
/// stream.
#[allow(clippy::too_many_arguments)]
fn run_starts_ladder<'a>(
    exec_ctx: ExecCtx<'a>,
    chain: &'a Chain<'a>,
    residual: Option<&Residual<'_>>,
    bound_nodes: &[Option<NodeId>],
    bound_slots: &[bool],
    batch_stream: Option<CandidateStream>,
    mut sink: AggregateSink<'a>,
) -> Result<AggregateSink<'a>> {
    let nslots = chain.hops.len() + 1;
    let can_parallel = sink.agg_specs.iter().all(AggSpec::is_parallel_mergeable)
        && super::parallel::can_run_parallel(exec_ctx.graph);

    let degree_plan = sink
        .agg_specs
        .iter()
        .all(AggSpec::is_pure_count)
        .then(|| MorselAggDegreePlan::prove(exec_ctx, chain, &sink, bound_slots))
        .flatten();

    if let Some(plan) = degree_plan {
        let owned_stream;
        let stream = match batch_stream.as_ref() {
            Some(s) => s,
            None => {
                let res = residual.expect("single-row caller supplies Residual");
                owned_stream = open_degree_plan_stream(exec_ctx, chain, res, bound_nodes, &plan)?;
                &owned_stream
            }
        };
        let valid = run_morsel_agg_degree_plan_on_stream(
            exec_ctx,
            chain,
            stream,
            bound_nodes,
            plan,
            can_parallel,
            &mut sink,
        )?;
        if valid {
            return Ok(sink);
        }
        let (key_specs, agg_specs) = sink.into_specs_and_drop();
        sink = AggregateSink::new(
            exec_ctx.graph,
            chain,
            exec_ctx.params,
            key_specs,
            agg_specs,
            nslots,
        )?;
    }

    let stream = match batch_stream {
        Some(s) => s,
        None => match bound_nodes[0] {
            Some(start_id) => CandidateStream::Ids(vec![start_id]),
            None => {
                let res = residual.expect("single-row caller supplies Residual");
                scan_stream(exec_ctx, &chain.start, res)?
            }
        },
    };
    run_morsel_agg_general_on_stream(
        exec_ctx,
        chain,
        &stream,
        bound_nodes,
        can_parallel,
        &mut sink,
    )?;
    Ok(sink)
}

/// Drive `rows` into `sink` using the highest-leverage start source:
/// 1. Split driving-row start equalities (`UNWIND ... AS id MATCH (u {id: id})-...`)
/// 2. Single entering row
/// 3. Multi-row slot-0-bound batch (`WITH u MATCH (u)-...`)
/// 4. Per-row fallback for multi-slot bindings or tight memory pools.
#[allow(clippy::too_many_arguments)]
pub(super) fn run_driving_rows<'a>(
    exec_ctx: ExecCtx<'a>,
    chain: &'a Chain<'a>,
    path: &PathPattern,
    conjuncts: &[Expr],
    driving_split: Option<&DrivingStartSplit>,
    rows: &[Row],
    mut sink: AggregateSink<'a>,
) -> Result<AggregateSink<'a>> {
    let nslots = chain.hops.len() + 1;

    if let Some(split) = driving_split {
        let (starts, _charge) = resolve_driving_starts(
            exec_ctx.graph,
            &path.nodes[0],
            conjuncts,
            &split.driving_eqs,
            rows,
            exec_ctx.params,
        )?;
        if starts.is_empty() {
            return Ok(sink);
        }
        let unbound = vec![None; nslots];
        let mut bound_slots = vec![false; nslots];
        bound_slots[0] = true;
        return run_starts_ladder(
            exec_ctx,
            chain,
            None,
            &unbound,
            &bound_slots,
            Some(CandidateStream::Ids(starts)),
            sink,
        );
    }

    if let [row] = rows {
        if let Some(bound_nodes) = extract_bound_nodes(chain, row) {
            let bound_slots: Vec<bool> = bound_nodes.iter().map(Option::is_some).collect();
            let compiled_slice = std::slice::from_ref(path);
            let scope = match_scope(exec_ctx.graph, row, compiled_slice);
            let residual = Residual {
                conjuncts,
                scope: &scope,
            };
            return run_starts_ladder(
                exec_ctx,
                chain,
                Some(&residual),
                &bound_nodes,
                &bound_slots,
                None,
                sink,
            );
        }
        return Ok(sink);
    }

    if let Some((starts, _charge)) = try_collect_slot0_bound_starts(chain, rows) {
        if starts.is_empty() {
            return Ok(sink);
        }
        let unbound = vec![None; nslots];
        let mut bound_slots = vec![false; nslots];
        bound_slots[0] = true;
        return run_starts_ladder(
            exec_ctx,
            chain,
            None,
            &unbound,
            &bound_slots,
            Some(CandidateStream::Ids(starts)),
            sink,
        );
    }

    let mut runner = PipelineRunner::new(exec_ctx, chain)?;
    for row in rows {
        let Some(bound_nodes) = extract_bound_nodes(chain, row) else {
            continue;
        };
        let starts = if let Some(start_id) = bound_nodes[0] {
            vec![start_id]
        } else {
            let compiled_slice = std::slice::from_ref(path);
            let scope = match_scope(exec_ctx.graph, row, compiled_slice);
            let residual = Residual {
                conjuncts,
                scope: &scope,
            };
            scan_segment(exec_ctx, &chain.start, &residual)?
        };
        if starts.is_empty() {
            continue;
        }
        sink.set_bound_nodes(bound_nodes);
        runner.execute(&starts, &chain.start, &mut sink)?;
    }
    Ok(sink)
}
