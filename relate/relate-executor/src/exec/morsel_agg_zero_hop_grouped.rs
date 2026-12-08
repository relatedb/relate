//! Parallel 0-hop grouped & multi-aggregate `MorselAgg` fold (`REL8-3026`).
//!
//! Answers 0-hop `MATCH (u:Label) [WHERE ...] RETURN/WITH <keys>, <aggs>` —
//! including arbitrary read-only key/aggregate expressions such as
//! `u.gender`, `substring(u.registration, 0, 4)`, `count(*)`, `sum(u.x)`,
//! `avg(u.x)`, `min(u.x)`, and `max(u.x)` — by partitioning [`CandidateStream`]
//! morsels across read-only MVCC workers via [`super::parallel::run_stream_parallel`],
//! filtering batches through `NodeBytecode` (`PreparedNodeFilter`, ADR-0720)
//! when compilable, accumulating into per-worker `IndexMap` group tables with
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
use crate::pattern_walk::{bind_node_stub, binding, node_candidate_stream, Binding};
use crate::row::Row;

use super::agg_fold::{finish_folded_rows, project_ranked_row, FoldOutput, FoldedReturn, Rank};
use super::candidates::node_ok;
use super::kernels::program::{compile_node, NodeTarget};
use super::morsel_agg::sync_group_charge;
use super::morsel_agg_types::AggAccum;
use super::morsel_pipeline::PreparedNodeFilter;
use super::parallel;
use super::parallel_budget;

enum ZeroHopKey<'a> {
    Node,
    NodeProp(NamedToken),
    Expr(&'a Expr),
}

enum ZeroHopAgg<'a> {
    CountStar,
    CountNode,
    CountNodeProp(NamedToken),
    CountExpr(&'a Expr),
    SumNodeProp(NamedToken),
    SumExpr(&'a Expr),
    AvgNodeProp(NamedToken),
    AvgExpr(&'a Expr),
    MinNodeProp(NamedToken),
    MinExpr(&'a Expr),
    MaxNodeProp(NamedToken),
    MaxExpr(&'a Expr),
}

impl ZeroHopAgg<'_> {
    fn new_accum(&self) -> AggAccum {
        match self {
            Self::CountStar => AggAccum::CountStar(0),
            Self::CountNode | Self::CountNodeProp(_) | Self::CountExpr(_) => AggAccum::Count(0),
            Self::SumNodeProp(_) | Self::SumExpr(_) => AggAccum::Sum {
                acc: SumAcc::new(Aggregate::Sum),
                distinct: None,
            },
            Self::AvgNodeProp(_) | Self::AvgExpr(_) => AggAccum::Avg {
                acc: SumAcc::new(Aggregate::Avg),
                distinct: None,
            },
            Self::MinNodeProp(_) | Self::MinExpr(_) => AggAccum::Extreme {
                kind: Extreme::Min,
                best: None,
            },
            Self::MaxNodeProp(_) | Self::MaxExpr(_) => AggAccum::Extreme {
                kind: Extreme::Max,
                best: None,
            },
        }
    }

    fn prop_token(&self) -> Option<&NamedToken> {
        match self {
            Self::CountNodeProp(p)
            | Self::SumNodeProp(p)
            | Self::AvgNodeProp(p)
            | Self::MinNodeProp(p)
            | Self::MaxNodeProp(p) => Some(p),
            _ => None,
        }
    }

    fn needs_row(&self) -> bool {
        matches!(
            self,
            Self::CountExpr(_)
                | Self::SumExpr(_)
                | Self::AvgExpr(_)
                | Self::MinExpr(_)
                | Self::MaxExpr(_)
        )
    }
}

fn classify_zero_hop_key<'a>(expr: &'a Expr, var: Option<&SmallName>) -> ZeroHopKey<'a> {
    if let Some(v) = var {
        if let Expr::Variable(name) = expr {
            if name == v {
                return ZeroHopKey::Node;
            }
        }
        if let Some((owner, prop)) = var_prop_named(expr) {
            if owner == v {
                return ZeroHopKey::NodeProp(prop);
            }
        }
    }
    ZeroHopKey::Expr(expr)
}

fn classify_zero_hop_agg<'a>(expr: &'a Expr, var: Option<&SmallName>) -> Option<ZeroHopAgg<'a>> {
    match expr {
        Expr::CountStar => Some(ZeroHopAgg::CountStar),
        Expr::Function {
            name,
            args,
            distinct,
        } => {
            if *distinct || args.len() != 1 {
                return None;
            }
            let kind = name.with_str(classify_aggregate)?;
            let arg = &args[0];
            if is_agg_expr(arg) {
                return None;
            }
            let prop_opt = var.and_then(|v| {
                var_prop_named(arg).and_then(|(owner, prop)| (owner == v).then_some(prop))
            });
            match kind {
                AggregateKind::Count => {
                    if let (Some(v), Expr::Variable(name)) = (var, arg) {
                        if name == v {
                            return Some(ZeroHopAgg::CountNode);
                        }
                    }
                    if let Some(prop) = prop_opt {
                        Some(ZeroHopAgg::CountNodeProp(prop))
                    } else {
                        Some(ZeroHopAgg::CountExpr(arg))
                    }
                }
                AggregateKind::Sum => Some(match prop_opt {
                    Some(prop) => ZeroHopAgg::SumNodeProp(prop),
                    None => ZeroHopAgg::SumExpr(arg),
                }),
                AggregateKind::Avg => Some(match prop_opt {
                    Some(prop) => ZeroHopAgg::AvgNodeProp(prop),
                    None => ZeroHopAgg::AvgExpr(arg),
                }),
                AggregateKind::Min => Some(match prop_opt {
                    Some(prop) => ZeroHopAgg::MinNodeProp(prop),
                    None => ZeroHopAgg::MinExpr(arg),
                }),
                AggregateKind::Max => Some(match prop_opt {
                    Some(prop) => ZeroHopAgg::MaxNodeProp(prop),
                    None => ZeroHopAgg::MaxExpr(arg),
                }),
                _ => None,
            }
        }
        _ => None,
    }
}

struct PartialTable {
    ungrouped: Option<Vec<AggAccum>>,
    groups: IndexMap<Vec<GroupKey>, (Vec<Value>, Vec<AggAccum>)>,
    retained: RetainedTotal,
    charge: WorkspaceCharge,
}

impl PartialTable {
    fn new(graph: &ExecGraph<'_>, grouped: bool, aggs: &[ZeroHopAgg<'_>]) -> Result<Self> {
        let mut retained = graph.retain_bytes(0)?;
        let ungrouped = if grouped {
            None
        } else {
            retained.add_group_landing(graph, 0, &[], 0, SeatShape::of::<AggAccum>(aggs.len()))?;
            Some(aggs.iter().map(ZeroHopAgg::new_accum).collect())
        };
        let charge = WorkspaceCharge::retain_with(|| retained.total())?;
        Ok(Self {
            ungrouped,
            groups: IndexMap::new(),
            retained,
            charge,
        })
    }

    fn merge_from(&mut self, graph: &ExecGraph<'_>, agg_count: usize, other: Self) -> Result<()> {
        let Self {
            ungrouped,
            groups,
            charge,
            ..
        } = other;
        if let (Some(dst), Some(src)) = (self.ungrouped.as_mut(), ungrouped) {
            for (a, b) in dst.iter_mut().zip(src) {
                a.merge_from(b, &mut self.retained, graph)?;
            }
        } else {
            for (group_keys, (key_vals, src_accs)) in groups {
                let map_slots = self.groups.len();
                match self.groups.entry(group_keys) {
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
        sync_group_charge(&self.retained, &mut self.charge)?;
        drop(charge);
        Ok(())
    }
}

struct WorkerScratch {
    surviving: Vec<NodeId>,
    key_bufs: Vec<Vec<Option<Value>>>,
    agg_bufs: Vec<Vec<Option<Value>>>,
    row: Row,
    _charge: WorkspaceCharge,
}

impl WorkerScratch {
    fn new(keys: &[ZeroHopKey<'_>], aggs: &[ZeroHopAgg<'_>], entering: &Row) -> Result<Self> {
        let mut buf_bytes = (BATCH_ROWS * std::mem::size_of::<NodeId>()) as u64;
        let mut key_bufs = Vec::with_capacity(keys.len());
        for k in keys {
            if matches!(k, ZeroHopKey::NodeProp(_)) {
                key_bufs.push(vec![None; BATCH_ROWS]);
                buf_bytes += crate::workspace::value_buffer_bytes(BATCH_ROWS);
            } else {
                key_bufs.push(Vec::new());
            }
        }
        let mut agg_bufs = Vec::with_capacity(aggs.len());
        for a in aggs {
            if a.prop_token().is_some() {
                agg_bufs.push(vec![None; BATCH_ROWS]);
                buf_bytes += crate::workspace::value_buffer_bytes(BATCH_ROWS);
            } else {
                agg_bufs.push(Vec::new());
            }
        }
        let _charge = WorkspaceCharge::retain(buf_bytes)?;
        Ok(Self {
            surviving: Vec::with_capacity(BATCH_ROWS),
            key_bufs,
            agg_bufs,
            row: entering.clone(),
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
    compile_node(np, &grouped)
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
    keys: &[ZeroHopKey<'_>],
    aggs: &[ZeroHopAgg<'_>],
    needs_row: bool,
    scratch: &mut WorkerScratch,
    table: &mut PartialTable,
) -> Result<ControlFlow<()>> {
    let graph = ctx.graph;
    let params = ctx.params;
    scratch.surviving.clear();

    if let Some(filter) = compiled_filter.as_mut() {
        graph.cancel_tick()?;
        let mut mask = SelectionMask::all_set(batch.len());
        filter.filter_batch(ctx, batch, &mut mask)?;
        if mask.count_ones(batch.len()) == 0 {
            return Ok(ControlFlow::Continue(()));
        }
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

    let n = scratch.surviving.len();
    if n == 0 {
        return Ok(ControlFlow::Continue(()));
    }

    for (k_idx, key) in keys.iter().enumerate() {
        if let ZeroHopKey::NodeProp(prop) = key {
            graph.node_prop_batch(&scratch.surviving, prop, &mut scratch.key_bufs[k_idx][..n]);
        }
    }
    for (a_idx, agg) in aggs.iter().enumerate() {
        if let Some(prop) = agg.prop_token() {
            graph.node_prop_batch(&scratch.surviving, prop, &mut scratch.agg_bufs[a_idx][..n]);
        }
    }

    let mut key_vals_scratch = Vec::with_capacity(keys.len());
    let mut group_keys_scratch = Vec::with_capacity(keys.len());
    for i in 0..n {
        let id = scratch.surviving[i];
        if needs_row {
            if let Some(name) = var_name {
                scratch
                    .row
                    .insert(name.to_owned(), bind_node_stub(graph, id));
            }
        }

        let accs: &mut [AggAccum] = if let Some(ungrouped) = table.ungrouped.as_mut() {
            ungrouped.as_mut_slice()
        } else {
            key_vals_scratch.clear();
            group_keys_scratch.clear();
            for (k_idx, key) in keys.iter().enumerate() {
                let val = match key {
                    ZeroHopKey::Node => bind_node_stub(graph, id),
                    ZeroHopKey::NodeProp(_) => {
                        scratch.key_bufs[k_idx][i].take().unwrap_or(Value::Null)
                    }
                    ZeroHopKey::Expr(expr) => eval(graph, &scratch.row, expr, params)?,
                };
                group_keys_scratch.push(GroupKey::new(&val));
                key_vals_scratch.push(val);
            }
            if !table.groups.contains_key(&group_keys_scratch) {
                table.retained.add_group_landing(
                    graph,
                    table.groups.len(),
                    &group_keys_scratch,
                    key_vals_scratch.len(),
                    SeatShape::of::<AggAccum>(aggs.len()),
                )?;
                let gk = std::mem::replace(&mut group_keys_scratch, Vec::with_capacity(keys.len()));
                let kv = std::mem::replace(&mut key_vals_scratch, Vec::with_capacity(keys.len()));
                let new_accs: Vec<AggAccum> = aggs.iter().map(ZeroHopAgg::new_accum).collect();
                table.groups.insert(gk, (kv, new_accs));
                table
                    .groups
                    .last_mut()
                    .expect("just inserted")
                    .1
                     .1
                    .as_mut_slice()
            } else {
                table
                    .groups
                    .get_mut(&group_keys_scratch)
                    .expect("checked contains_key")
                    .1
                    .as_mut_slice()
            }
        };

        for (a_idx, agg) in aggs.iter().enumerate() {
            match agg {
                ZeroHopAgg::CountStar => accs[a_idx].add_count(1)?,
                ZeroHopAgg::CountNode => {
                    accs[a_idx].offer_node(graph, id, &mut table.retained)?;
                }
                ZeroHopAgg::CountNodeProp(_)
                | ZeroHopAgg::SumNodeProp(_)
                | ZeroHopAgg::AvgNodeProp(_)
                | ZeroHopAgg::MinNodeProp(_)
                | ZeroHopAgg::MaxNodeProp(_) => {
                    let val = scratch.agg_bufs[a_idx][i].take().unwrap_or(Value::Null);
                    accs[a_idx].offer_val(graph, &val, &mut table.retained)?;
                }
                ZeroHopAgg::CountExpr(expr)
                | ZeroHopAgg::SumExpr(expr)
                | ZeroHopAgg::AvgExpr(expr)
                | ZeroHopAgg::MinExpr(expr)
                | ZeroHopAgg::MaxExpr(expr) => {
                    let val = eval(graph, &scratch.row, expr, params)?;
                    accs[a_idx].offer_val(graph, &val, &mut table.retained)?;
                }
            }
        }
    }

    sync_group_charge(&table.retained, &mut table.charge)?;
    Ok(ControlFlow::Continue(()))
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
    if !parallel::can_run_parallel(graph) {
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
            keys.push(classify_zero_hop_key(&item.expr, var_opt));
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
    if parallel_budget::zero_hop_filter_budget(est_nodes, has_subquery)
        .decide(est_nodes, configured)
        .is_none()
    {
        return Ok(None);
    }

    let stream = node_candidate_stream(graph, np, entering, params, conjuncts)?;
    let grouped = !keys.is_empty();

    if stream.is_empty() {
        let out = if grouped {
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
    let needs_row = keys.iter().any(|k| matches!(k, ZeroHopKey::Expr(_)))
        || aggs.iter().any(ZeroHopAgg::needs_row);
    let n_starts = parallel_budget::stream_estimated_len(&stream, graph);
    let budget = parallel_budget::zero_hop_filter_budget(n_starts, has_subquery);

    let prop_buf_count = keys
        .iter()
        .filter(|k| matches!(k, ZeroHopKey::NodeProp(_)))
        .count()
        + aggs.iter().filter(|a| a.prop_token().is_some()).count();
    let per_worker = ((BATCH_ROWS * std::mem::size_of::<NodeId>()) as u64
        + (prop_buf_count as u64) * crate::workspace::value_buffer_bytes(BATCH_ROWS))
    .max(CHARGE_QUANTUM_BYTES);

    let coordinator = PartialTable::new(graph, grouped, &aggs)?;
    let final_table = if let Some(merged) = parallel::run_stream_parallel(
        exec_ctx,
        &stream,
        budget,
        per_worker,
        coordinator,
        |worker_ctx, source| {
            let mut local = PartialTable::new(worker_ctx.graph, grouped, &aggs)?;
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
                    needs_row,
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
        let mut serial = PartialTable::new(graph, grouped, &aggs)?;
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
                needs_row,
                &mut scratch,
                &mut serial,
            )
        })?;
        serial
    };

    let out: Vec<Row> = if let Some(ungrouped) = final_table.ungrouped {
        let vals: Vec<Value> = ungrouped
            .into_iter()
            .map(AggAccum::finish)
            .collect::<Result<_>>()?;
        vec![project_ranked_row(output.items, &ranks, &[], |a| {
            vals[a].clone()
        })]
    } else {
        let mut out_rows = Vec::with_capacity(final_table.groups.len());
        for (key_vals, accs) in final_table.groups.into_values() {
            let vals: Vec<Value> = accs
                .into_iter()
                .map(AggAccum::finish)
                .collect::<Result<_>>()?;
            out_rows.push(project_ranked_row(output.items, &ranks, &key_vals, |a| {
                vals[a].clone()
            }));
        }
        out_rows
    };

    Ok(Some(finish_folded_rows(graph, output, out)?))
}
