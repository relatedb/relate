//! Parallel 0-hop grouped & multi-aggregate `MorselAgg` fold (`REL8-3026`).
//!
//! Answers 0-hop `MATCH (u:Label) [WHERE ...] RETURN/WITH <keys>, <aggs>` —
//! including arbitrary read-only key/aggregate expressions such as
//! `u.gender`, `substring(u.registration, 0, 4)`, `count(*)`, `sum(u.x)`,
//! `avg(u.x)`, `min(u.x)`, and `max(u.x)` — by partitioning [`CandidateStream`]
//! morsels across read-only MVCC workers via [`super::parallel::run_stream_parallel`],
//! filtering batches through `NodeBytecode` (`PreparedNodeFilter`, ADR-0720)
//! when compilable, accumulating into per-worker `TableStorage` tables with
//! strict `RetainedTotal` + `WorkspaceCharge` accounting, and merging on the
//! coordinator via [`AggAccum::merge_from`].

use std::collections::{BTreeMap, HashSet};
use std::ops::ControlFlow;

use indexmap::map::Entry;
use indexmap::IndexMap;

use relate_core::tokens::{WorkspaceCharge, CHARGE_QUANTUM_BYTES};
use relate_core::{NodeId, Result, Value};
use relate_ir::{
    classify_aggregate, var_prop_named, AggregateKind, Expr, NodePattern, PathPattern,
};
use relate_names::{NamedToken, SmallName};

use crate::ctx::ExecCtx;
use crate::eval::bytecode::{SelectionMask, BATCH_ROWS};
use crate::eval::{eval, expr_vars, is_agg_expr, predicate_holds, Aggregate, Extreme, SumAcc};
use crate::group_key::GroupKey;
use crate::overlay::{ExecGraph, RetainedTotal, SeatShape};
use crate::pattern_walk::{
    bind_node_stub, binding, node_candidate_stream, node_candidates, Binding, CandidateStream,
};
use crate::row::Row;

use super::agg_fold::{finish_folded_rows, project_ranked_row, FoldOutput, FoldedReturn, Rank};
use super::candidates::node_ok;
use super::columnar_agg;
use super::kernels::program::{compile_node_in_scope, NodeTarget};
use super::morsel_agg::sync_group_charge;
use super::morsel_agg_types::{AggAccum, TableStorage};
use super::morsel_pipeline::PreparedNodeFilter;
use super::parallel;
use super::parallel_budget;

/// One 0-hop operand shared by grouping keys and aggregate arguments.
pub(super) enum ZeroHopOperand<'a> {
    Star,
    Node,
    Prop(NamedToken),
    Expr(&'a Expr),
}

impl ZeroHopOperand<'_> {
    fn prop_token(&self) -> Option<&NamedToken> {
        match self {
            Self::Prop(p) => Some(p),
            _ => None,
        }
    }

    fn needs_row(&self) -> bool {
        matches!(self, Self::Expr(_))
    }
}

pub(super) struct ZeroHopAgg<'a> {
    pub(super) kind: AggregateKind,
    pub(super) operand: ZeroHopOperand<'a>,
}

impl ZeroHopAgg<'_> {
    fn new_accum(&self) -> AggAccum {
        match self.kind {
            AggregateKind::Count if matches!(self.operand, ZeroHopOperand::Star) => {
                AggAccum::CountStar(0)
            }
            AggregateKind::Count => AggAccum::Count(0),
            AggregateKind::Sum => AggAccum::Sum {
                acc: SumAcc::new(Aggregate::Sum),
                distinct: None,
            },
            AggregateKind::Avg => AggAccum::Avg {
                acc: SumAcc::new(Aggregate::Avg),
                distinct: None,
            },
            AggregateKind::Min => AggAccum::Extreme {
                kind: Extreme::Min,
                best: None,
            },
            AggregateKind::Max => AggAccum::Extreme {
                kind: Extreme::Max,
                best: None,
            },
            _ => unreachable!("classify_zero_hop_agg only admits Count/Sum/Avg/Min/Max"),
        }
    }
}

fn classify_operand<'a>(expr: &'a Expr, var: Option<&SmallName>) -> ZeroHopOperand<'a> {
    if let Some(v) = var {
        if let Expr::Variable(name) = expr {
            if name == v {
                return ZeroHopOperand::Node;
            }
        }
        if let Some((owner, prop)) = var_prop_named(expr) {
            if owner == v {
                return ZeroHopOperand::Prop(prop);
            }
        }
    }
    ZeroHopOperand::Expr(expr)
}

fn classify_zero_hop_agg<'a>(expr: &'a Expr, var: Option<&SmallName>) -> Option<ZeroHopAgg<'a>> {
    match expr {
        Expr::CountStar => Some(ZeroHopAgg {
            kind: AggregateKind::Count,
            operand: ZeroHopOperand::Star,
        }),
        Expr::Function {
            name,
            args,
            distinct,
        } => {
            if *distinct || args.len() != 1 {
                return None;
            }
            let kind = name.with_str(classify_aggregate)?;
            if !matches!(
                kind,
                AggregateKind::Count
                    | AggregateKind::Sum
                    | AggregateKind::Avg
                    | AggregateKind::Min
                    | AggregateKind::Max
            ) {
                return None;
            }
            let arg = &args[0];
            if is_agg_expr(arg) {
                return None;
            }
            let operand = classify_operand(arg, var);
            // Non-count aggregates over a bare node variable decline to the
            // general evaluator's typed error path.
            if kind != AggregateKind::Count && matches!(operand, ZeroHopOperand::Node) {
                return None;
            }
            Some(ZeroHopAgg { kind, operand })
        }
        _ => None,
    }
}

struct PartialTable {
    storage: TableStorage,
    retained: RetainedTotal,
    charge: WorkspaceCharge,
}

impl PartialTable {
    fn new(graph: &ExecGraph<'_>, has_keys: bool, aggs: &[ZeroHopAgg<'_>]) -> Result<Self> {
        let mut retained = graph.retain_bytes(0)?;
        let storage = if has_keys {
            TableStorage::Grouped(IndexMap::new())
        } else {
            retained.add_group_landing(graph, 0, &[], 0, SeatShape::of::<AggAccum>(aggs.len()))?;
            TableStorage::Ungrouped(aggs.iter().map(ZeroHopAgg::new_accum).collect())
        };
        let charge = WorkspaceCharge::retain_with(|| retained.total())?;
        Ok(Self {
            storage,
            retained,
            charge,
        })
    }

    fn merge_from(&mut self, graph: &ExecGraph<'_>, agg_count: usize, other: Self) -> Result<()> {
        let Self {
            storage: other_storage,
            charge,
            ..
        } = other;
        match (&mut self.storage, other_storage) {
            (TableStorage::Ungrouped(dst), TableStorage::Ungrouped(src)) => {
                for (a, b) in dst.iter_mut().zip(src) {
                    a.merge_from(b, &mut self.retained, graph)?;
                }
            }
            (TableStorage::Grouped(dst), TableStorage::Grouped(src)) => {
                for (group_keys, (key_vals, src_accs)) in src {
                    let map_slots = dst.len();
                    match dst.entry(group_keys) {
                        Entry::Occupied(mut entry) => {
                            let (_, dst_accs) = entry.get_mut();
                            for (a, b) in dst_accs.iter_mut().zip(src_accs) {
                                a.merge_from(b, &mut self.retained, graph)?;
                            }
                        }
                        Entry::Vacant(entry) => {
                            self.retained.add_group_landing(
                                graph,
                                map_slots,
                                entry.key(),
                                key_vals.len(),
                                SeatShape::of::<AggAccum>(agg_count),
                            )?;
                            for acc in &src_accs {
                                acc.charge_moved_payload(&mut self.retained, graph)?;
                            }
                            entry.insert((key_vals, src_accs));
                        }
                    }
                }
            }
            _ => unreachable!("worker and coordinator PartialTable shapes always match"),
        }
        drop(charge);
        sync_group_charge(&self.retained, &mut self.charge)?;
        Ok(())
    }
}

struct WorkerScratch {
    surviving: Vec<NodeId>,
    key_bufs: Vec<Option<columnar_agg::PropBatch>>,
    agg_bufs: Vec<Option<columnar_agg::PropBatch>>,
    key_vals: Vec<Value>,
    group_keys: Vec<GroupKey>,
    row: Row,
    needs_row: bool,
    _charge: WorkspaceCharge,
}

impl WorkerScratch {
    fn byte_size(keys: &[ZeroHopOperand<'_>], aggs: &[ZeroHopAgg<'_>]) -> u64 {
        let prop_bufs = keys.iter().filter(|k| k.prop_token().is_some()).count()
            + aggs
                .iter()
                .filter(|a| a.operand.prop_token().is_some())
                .count();
        (BATCH_ROWS * std::mem::size_of::<NodeId>()) as u64
            + (prop_bufs as u64) * crate::workspace::value_buffer_bytes(BATCH_ROWS)
            + crate::workspace::value_buffer_bytes(keys.len())
            + (keys.len() * std::mem::size_of::<GroupKey>()) as u64
    }

    fn new(keys: &[ZeroHopOperand<'_>], aggs: &[ZeroHopAgg<'_>], entering: &Row) -> Result<Self> {
        let buf_bytes = Self::byte_size(keys, aggs);
        let _charge = WorkspaceCharge::retain(buf_bytes)?;
        let key_bufs = keys
            .iter()
            .map(|k| k.prop_token().map(|_| columnar_agg::PropBatch::new()))
            .collect();
        let agg_bufs = aggs
            .iter()
            .map(|a| {
                a.operand
                    .prop_token()
                    .map(|_| columnar_agg::PropBatch::new())
            })
            .collect();
        let needs_row = keys.iter().any(ZeroHopOperand::needs_row)
            || aggs.iter().any(|a| a.operand.needs_row());
        Ok(Self {
            surviving: Vec::with_capacity(BATCH_ROWS),
            key_bufs,
            agg_bufs,
            key_vals: Vec::with_capacity(keys.len()),
            group_keys: Vec::with_capacity(keys.len()),
            row: entering.clone(),
            needs_row,
            _charge,
        })
    }
}

fn try_compile_zero_hop_target<'a>(
    np: &'a NodePattern,
    conjuncts: &'a [Expr],
    var: Option<&SmallName>,
    entering: &Row,
) -> Option<NodeTarget<'a>> {
    if !entering.is_empty() {
        return None;
    }
    let mut grouped: BTreeMap<SmallName, Vec<&Expr>> = BTreeMap::new();
    let mut vars = HashSet::new();
    for conj in conjuncts {
        vars.clear();
        expr_vars(conj, &mut vars);
        let v = var?;
        if vars.len() != 1 || !v.with_str(|vs| vars.iter().all(|name| name == vs)) {
            return None;
        }
        grouped.entry(v.clone()).or_default().push(conj);
    }
    compile_node_in_scope(np, &grouped, crate::eval::ValueScope::none())
}

#[allow(clippy::too_many_arguments)]
fn select_surviving(
    ctx: ExecCtx<'_>,
    batch: &[NodeId],
    np: &NodePattern,
    var_name: Option<&str>,
    entering: &Row,
    conjuncts: &[Expr],
    compiled_filter: &mut Option<PreparedNodeFilter<'_>>,
    scratch: &mut WorkerScratch,
) -> Result<usize> {
    let graph = ctx.graph;
    let params = ctx.params;
    scratch.surviving.clear();

    if let Some(filter) = compiled_filter.as_mut() {
        graph.cancel_tick()?;
        let mut mask = SelectionMask::all_set(batch.len());
        filter.filter_batch(ctx, batch, &mut mask)?;
        for idx in mask.iter_set(batch.len()) {
            scratch.surviving.push(batch[idx]);
        }
    } else {
        for &id in batch {
            graph.cancel_tick()?;
            if !node_ok(graph, id, np, entering, params)? {
                continue;
            }
            if let Some(name) = var_name {
                scratch
                    .row
                    .insert(name.to_owned(), bind_node_stub(graph, id));
            }
            if let Some(inline_where) = &np.where_clause {
                if !predicate_holds(graph, &scratch.row, inline_where, params)? {
                    continue;
                }
            }
            let mut holds = true;
            for conj in conjuncts {
                if !predicate_holds(graph, &scratch.row, conj, params)? {
                    holds = false;
                    break;
                }
            }
            if holds {
                scratch.surviving.push(id);
            }
        }
    }
    Ok(scratch.surviving.len())
}

#[allow(clippy::too_many_arguments)]
fn slot_for_row<'t>(
    graph: &ExecGraph<'_>,
    params: &BTreeMap<String, Value>,
    id: NodeId,
    row_idx: usize,
    keys: &[ZeroHopOperand<'_>],
    aggs: &[ZeroHopAgg<'_>],
    scratch: &mut WorkerScratch,
    storage: &'t mut TableStorage,
    retained: &mut RetainedTotal,
) -> Result<&'t mut [AggAccum]> {
    match storage {
        TableStorage::Ungrouped(accs) => Ok(accs.as_mut_slice()),
        TableStorage::Grouped(groups) => {
            scratch.key_vals.clear();
            scratch.group_keys.clear();
            for (k_idx, key) in keys.iter().enumerate() {
                let val = match key {
                    ZeroHopOperand::Node => bind_node_stub(graph, id),
                    ZeroHopOperand::Prop(_) => scratch.key_bufs[k_idx]
                        .as_mut()
                        .expect("prop buf")
                        .value(row_idx),
                    ZeroHopOperand::Expr(expr) => eval(graph, &scratch.row, expr, params)?,
                    ZeroHopOperand::Star => unreachable!("keys never hold Star"),
                };
                scratch.group_keys.push(GroupKey::new(&val));
                scratch.key_vals.push(val);
            }
            let map_slots = groups.len();
            let gk = std::mem::replace(&mut scratch.group_keys, Vec::with_capacity(keys.len()));
            match groups.entry(gk) {
                Entry::Occupied(entry) => Ok(entry.into_mut().1.as_mut_slice()),
                Entry::Vacant(entry) => {
                    retained.add_group_landing(
                        graph,
                        map_slots,
                        entry.key(),
                        scratch.key_vals.len(),
                        SeatShape::of::<AggAccum>(aggs.len()),
                    )?;
                    let kv =
                        std::mem::replace(&mut scratch.key_vals, Vec::with_capacity(keys.len()));
                    let new_accs: Vec<AggAccum> = aggs.iter().map(ZeroHopAgg::new_accum).collect();
                    Ok(entry.insert((kv, new_accs)).1.as_mut_slice())
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_grouped_batch(
    ctx: ExecCtx<'_>,
    batch: &[NodeId],
    np: &NodePattern,
    var_name: Option<&str>,
    entering: &Row,
    conjuncts: &[Expr],
    compiled_filter: &mut Option<PreparedNodeFilter<'_>>,
    keys: &[ZeroHopOperand<'_>],
    aggs: &[ZeroHopAgg<'_>],
    scratch: &mut WorkerScratch,
    table: &mut PartialTable,
) -> Result<ControlFlow<()>> {
    let n = select_surviving(
        ctx,
        batch,
        np,
        var_name,
        entering,
        conjuncts,
        compiled_filter,
        scratch,
    )?;
    if n == 0 {
        return Ok(ControlFlow::Continue(()));
    }

    let graph = ctx.graph;
    let params = ctx.params;
    for (k_idx, key) in keys.iter().enumerate() {
        if let Some(prop) = key.prop_token() {
            scratch.key_bufs[k_idx].as_mut().expect("prop buf").load(
                graph,
                &scratch.surviving,
                prop,
            )?;
        }
    }
    for (a_idx, agg) in aggs.iter().enumerate() {
        if let Some(prop) = agg.operand.prop_token() {
            scratch.agg_bufs[a_idx].as_mut().expect("prop buf").load(
                graph,
                &scratch.surviving,
                prop,
            )?;
        }
    }

    for i in 0..n {
        let id = scratch.surviving[i];
        if scratch.needs_row {
            if let Some(name) = var_name {
                scratch
                    .row
                    .insert(name.to_owned(), bind_node_stub(graph, id));
            }
        }

        let accs = slot_for_row(
            graph,
            params,
            id,
            i,
            keys,
            aggs,
            scratch,
            &mut table.storage,
            &mut table.retained,
        )?;
        for (a_idx, agg) in aggs.iter().enumerate() {
            match &agg.operand {
                ZeroHopOperand::Star => accs[a_idx].add_count(1)?,
                ZeroHopOperand::Node => {
                    accs[a_idx].offer_node(graph, id, &mut table.retained)?;
                }
                ZeroHopOperand::Prop(_) => {
                    let val = scratch.agg_bufs[a_idx].as_mut().expect("prop buf").value(i);
                    accs[a_idx].offer_val(graph, &val, &mut table.retained)?;
                }
                ZeroHopOperand::Expr(expr) => {
                    let val = eval(graph, &scratch.row, expr, params)?;
                    accs[a_idx].offer_val(graph, &val, &mut table.retained)?;
                }
            }
        }
    }

    sync_group_charge(&table.retained, &mut table.charge)?;
    Ok(ControlFlow::Continue(()))
}

/// Fold every whole row group whose zone answers the predicate into a partial
/// table without decoding it and return the candidate stream without their
/// ids. `None` when the fold's shape has no zone answer, no tier serves the
/// zones, or no group is entailed.
fn zone_prepass(
    graph: &ExecGraph<'_>,
    params: &BTreeMap<String, Value>,
    np: &NodePattern,
    conjuncts: &[Expr],
    compiled: Option<&NodeTarget<'_>>,
    keys: &[ZeroHopOperand<'_>],
    aggs: &[ZeroHopAgg<'_>],
) -> Result<Option<(PartialTable, CandidateStream)>> {
    if !graph.base().has_column_source() {
        return Ok(None);
    }
    let Some(target) = compiled else {
        return Ok(None);
    };
    let Some(zone) = columnar_agg::zone_answer(&target.prog, np, keys, aggs) else {
        return Ok(None);
    };
    let bound = eval(graph, &Row::new(), &zone.bound, params)?;
    let candidates = node_candidates(graph, np, &Row::new(), params, conjuncts)?;
    let Some(buckets) = graph.node_zone_groups(&candidates, std::slice::from_ref(&zone.key))?
    else {
        return Ok(None);
    };
    let mut table: Option<PartialTable> = None;
    let mut kept = Vec::new();
    for bucket in &buckets {
        let ids: Vec<NodeId> = bucket
            .indices
            .iter()
            .map(|&index| candidates[index])
            .collect();
        // A group folds from its zone only when every one of its rows is a
        // candidate (a label filter or a seek would leave rows uncounted).
        let entailed = bucket.rows == ids.len()
            && bucket
                .zones
                .first()
                .and_then(Option::as_ref)
                .is_some_and(|zone_bounds| {
                    columnar_agg::zone_bounds_are_values(aggs, zone_bounds)
                        && columnar_agg::zone_entails(zone.op, &bound, zone_bounds)
                });
        if !entailed {
            kept.extend(ids);
            continue;
        }
        if table.is_none() {
            table = Some(PartialTable::new(graph, false, aggs)?);
        }
        let zone_bounds = bucket.zones[0]
            .as_ref()
            .expect("an entailed group carries its predicate zone");
        let partial = table
            .as_mut()
            .expect("a table was created for an entailed group");
        let accs = partial
            .storage
            .ungrouped_mut()
            .expect("no grouping key means an ungrouped table");
        columnar_agg::fold_zone(
            accs,
            aggs,
            ids.len(),
            zone_bounds,
            graph,
            &mut partial.retained,
        )?;
    }
    match table {
        Some(mut table) => {
            sync_group_charge(&table.retained, &mut table.charge)?;
            Ok(Some((table, CandidateStream::Ids(kept))))
        }
        None => Ok(None),
    }
}

/// Parallelize 0-hop grouped (and non-count ungrouped) `MorselAgg` over a
/// read-only MVCC snapshot via [`parallel::run_stream_parallel`].
pub(super) fn try_fold_zero_hop_parallel_grouped(
    graph: &ExecGraph<'_>,
    rows: &[Row],
    path: &PathPattern,
    conjuncts: &[Expr],
    output: &FoldOutput<'_>,
    params: &BTreeMap<String, Value>,
) -> Result<Option<FoldedReturn>> {
    // A graph with an attached column source takes this fold whether or not
    // the scan is worth parallelizing: the serial branch is the column
    // origin, not a duplicate matcher path. Multi-predicate scans keep the
    // batch filter's plan, as the columnar origin always has.
    let column_origin = graph.base().has_column_source() && conjuncts.len() <= 1;
    if !column_origin && !parallel::can_run_parallel(graph) {
        return Ok(None);
    }
    let [entering] = rows else {
        return Ok(None);
    };
    if path.selector.is_some() || path.where_clause.is_some() {
        return Ok(None);
    }
    let ([np], true) = (&path.nodes[..], path.rels.is_empty()) else {
        return Ok(None);
    };
    let (var_opt, var_name): (Option<&SmallName>, Option<String>) = match binding(np, entering) {
        Binding::Unbound(var) => (Some(var), Some(var.to_string())),
        Binding::Anonymous => (None, None),
        Binding::Bound(_) | Binding::Mismatch => return Ok(None),
    };

    let mut keys = Vec::new();
    let mut aggs = Vec::new();
    let mut ranks = Vec::with_capacity(output.items.len());
    for item in output.items {
        if is_agg_expr(&item.expr) {
            let Some(agg) = classify_zero_hop_agg(&item.expr, var_opt) else {
                return Ok(None);
            };
            ranks.push(Rank::Agg(aggs.len()));
            aggs.push(agg);
        } else {
            ranks.push(Rank::Key(keys.len()));
            keys.push(classify_operand(&item.expr, var_opt));
        }
    }
    if aggs.is_empty() {
        return Ok(None);
    }

    let exec_ctx = ExecCtx::new(graph, params);
    if super::frontier::ms_bfs::has_batch_exists_conjunct(exec_ctx, conjuncts, var_opt) {
        return Ok(None);
    }

    let has_subquery = conjuncts.iter().any(|e| e.any(&mut Expr::reads_graph))
        || np
            .where_clause
            .as_ref()
            .is_some_and(|e| e.any(&mut Expr::reads_graph))
        || output
            .items
            .iter()
            .any(|item| item.expr.any(&mut Expr::reads_graph));
    let configured = relate_core::resolve_query_threads();
    let est_nodes =
        usize::try_from(parallel_budget::seed_node_count(graph.base(), np)).unwrap_or(usize::MAX);
    if !column_origin
        && parallel_budget::zero_hop_filter_budget(est_nodes, has_subquery)
            .decide(est_nodes, configured)
            .is_none()
    {
        return Ok(None);
    }

    let stream = node_candidate_stream(graph, np, entering, params, conjuncts)?;
    let has_keys = !keys.is_empty();

    if stream.is_empty() {
        let out = if has_keys {
            Vec::new()
        } else {
            let accs: Vec<AggAccum> = aggs.iter().map(ZeroHopAgg::new_accum).collect();
            let vals: Vec<Value> = accs
                .into_iter()
                .map(AggAccum::finish)
                .collect::<Result<_>>()?;
            vec![project_ranked_row(output.items, &ranks, &[], |a| {
                vals[a].clone()
            })]
        };
        return Ok(Some(finish_folded_rows(graph, output, out)?));
    }

    let compiled_target = try_compile_zero_hop_target(np, conjuncts, var_opt, entering);
    let (stream, zone_table) = match zone_prepass(
        graph,
        params,
        np,
        conjuncts,
        compiled_target.as_ref(),
        &keys,
        &aggs,
    )? {
        Some((table, residual)) => (residual, Some(table)),
        None => (stream, None),
    };
    let n_starts = parallel_budget::stream_estimated_len(&stream, graph);
    let budget = parallel_budget::zero_hop_filter_budget(n_starts, has_subquery);
    let per_worker = WorkerScratch::byte_size(&keys, &aggs).max(CHARGE_QUANTUM_BYTES);

    let coordinator = PartialTable::new(graph, has_keys, &aggs)?;
    let mut final_table = if let Some(merged) = parallel::run_stream_parallel(
        exec_ctx,
        &stream,
        budget,
        per_worker,
        coordinator,
        |worker_ctx, source| {
            let mut local = PartialTable::new(worker_ctx.graph, has_keys, &aggs)?;
            let mut scratch = WorkerScratch::new(&keys, &aggs, entering)?;
            let mut filter = match &compiled_target {
                Some(target) => Some(PreparedNodeFilter::prepare(worker_ctx, target)?),
                None => None,
            };
            source.for_each_batch(worker_ctx.graph, |batch| {
                eval_grouped_batch(
                    worker_ctx,
                    batch,
                    np,
                    var_name.as_deref(),
                    entering,
                    conjuncts,
                    &mut filter,
                    &keys,
                    &aggs,
                    &mut scratch,
                    &mut local,
                )
            })?;
            Ok(local)
        },
        |acc, part| acc.merge_from(graph, aggs.len(), part),
    )? {
        merged
    } else {
        let mut serial = PartialTable::new(graph, has_keys, &aggs)?;
        let mut scratch = WorkerScratch::new(&keys, &aggs, entering)?;
        let mut filter = match &compiled_target {
            Some(target) => Some(PreparedNodeFilter::prepare(exec_ctx, target)?),
            None => None,
        };
        stream.for_each_batch(graph, BATCH_ROWS, |batch| {
            eval_grouped_batch(
                exec_ctx,
                batch,
                np,
                var_name.as_deref(),
                entering,
                conjuncts,
                &mut filter,
                &keys,
                &aggs,
                &mut scratch,
                &mut serial,
            )
        })?;
        serial
    };

    if let Some(zone) = zone_table {
        final_table.merge_from(graph, aggs.len(), zone)?;
    }
    #[cfg(test)]
    columnar_agg::note_peak_retained(final_table.retained.total());

    let out: Vec<Row> = match final_table.storage {
        TableStorage::Ungrouped(accs) => {
            let vals: Vec<Value> = accs
                .into_iter()
                .map(AggAccum::finish)
                .collect::<Result<_>>()?;
            vec![project_ranked_row(output.items, &ranks, &[], |a| {
                vals[a].clone()
            })]
        }
        TableStorage::Grouped(groups) => {
            let mut out_rows = Vec::with_capacity(groups.len());
            for (key_vals, accs) in groups.into_values() {
                let vals: Vec<Value> = accs
                    .into_iter()
                    .map(AggAccum::finish)
                    .collect::<Result<_>>()?;
                out_rows.push(project_ranked_row(output.items, &ranks, &key_vals, |a| {
                    vals[a].clone()
                }));
            }
            out_rows
        }
    };

    Ok(Some(finish_folded_rows(graph, output, out)?))
}
