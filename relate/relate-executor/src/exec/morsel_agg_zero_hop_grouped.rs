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

use std::collections::BTreeMap;

use indexmap::map::Entry;
use indexmap::IndexMap;

use relate_core::tokens::{WorkspaceCharge, CHARGE_QUANTUM_BYTES};
use relate_core::{NodeId, Result, Value};
use relate_ir::{classify_aggregate, var_prop_named, AggregateKind, Expr, PathPattern};
use relate_names::{NamedToken, SmallName};

use crate::ctx::ExecCtx;
use crate::eval::bytecode::BATCH_ROWS;
use crate::eval::{eval, is_agg_expr, Aggregate, Extreme, SumAcc};
use crate::group_key::GroupKey;
use crate::overlay::{ExecGraph, RetainedTotal, SeatShape};
use crate::pattern_walk::bind_node_stub;
use crate::row::Row;

use super::agg_fold::{finish_folded_rows, FoldOutput, FoldedReturn, Rank};
use super::morsel_agg::sync_group_charge;
use super::morsel_agg_types::{push_finished_group_rows, AggAccum};
use super::morsel_zero_hop_kit::{ParallelZeroHop, ZeroHopFilter, ZeroHopMatch};
use super::parallel::{self, BatchSource};

/// One 0-hop operand shared by grouping keys and aggregate arguments.
pub(super) enum ZeroHopOperand<'a> {
    Star,
    Node,
    /// Bare `id(var)` call on the scanned node variable: evaluated directly
    /// from `NodeId` without materializing `Arc<Node>` or a `Row` (REL8-3252).
    NodeId,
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
    kind: AggregateKind,
    operand: ZeroHopOperand<'a>,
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
        if super::expr_safety::id_call_variable(expr) == Some(v) {
            return ZeroHopOperand::NodeId;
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

enum TableStorage {
    Ungrouped(Vec<AggAccum>),
    Grouped(IndexMap<Vec<GroupKey>, (Vec<Value>, Vec<AggAccum>)>),
}

enum TableGroups {
    Ungrouped(std::option::IntoIter<(Vec<Value>, Vec<AggAccum>)>),
    Grouped(indexmap::map::IntoValues<Vec<GroupKey>, (Vec<Value>, Vec<AggAccum>)>),
}

impl Iterator for TableGroups {
    type Item = (Vec<Value>, Vec<AggAccum>);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Ungrouped(it) => it.next(),
            Self::Grouped(it) => it.next(),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::Ungrouped(it) => it.size_hint(),
            Self::Grouped(it) => it.size_hint(),
        }
    }
}

impl TableStorage {
    fn into_group_rows(self) -> TableGroups {
        match self {
            Self::Ungrouped(accs) => TableGroups::Ungrouped(Some((Vec::new(), accs)).into_iter()),
            Self::Grouped(groups) => TableGroups::Grouped(groups.into_values()),
        }
    }
}

pub(super) struct PartialTable {
    storage: TableStorage,
    retained: RetainedTotal,
    charge: WorkspaceCharge,
    /// The rows that survived the node filter: what PROFILE reports as the
    /// `MATCH`'s rows when this fold answers it (#1580). Merged across lanes.
    matched: u64,
}

impl PartialTable {
    pub(super) fn new(
        graph: &ExecGraph<'_>,
        has_keys: bool,
        aggs: &[ZeroHopAgg<'_>],
    ) -> Result<Self> {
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
            matched: 0,
        })
    }

    fn merge_from(&mut self, graph: &ExecGraph<'_>, agg_count: usize, other: Self) -> Result<()> {
        let Self {
            storage: other_storage,
            charge,
            matched,
            ..
        } = other;
        self.matched = self.matched.saturating_add(matched);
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

pub(super) struct WorkerScratch {
    pub(super) surviving: Vec<NodeId>,
    key_bufs: Vec<Option<Vec<Option<Value>>>>,
    agg_bufs: Vec<Option<Vec<Option<Value>>>>,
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

    pub(super) fn new(
        keys: &[ZeroHopOperand<'_>],
        aggs: &[ZeroHopAgg<'_>],
        entering: &Row,
    ) -> Result<Self> {
        let buf_bytes = Self::byte_size(keys, aggs);
        let _charge = WorkspaceCharge::retain(buf_bytes)?;
        let key_bufs = keys
            .iter()
            .map(|k| k.prop_token().map(|_| vec![None; BATCH_ROWS]))
            .collect();
        let agg_bufs = aggs
            .iter()
            .map(|a| a.operand.prop_token().map(|_| vec![None; BATCH_ROWS]))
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
                    ZeroHopOperand::NodeId => Value::Int(id),
                    ZeroHopOperand::Prop(_) => scratch.key_bufs[k_idx].as_mut().expect("prop buf")
                        [row_idx]
                        .take()
                        .unwrap_or(Value::Null),
                    ZeroHopOperand::Expr(expr) => eval(graph, &scratch.row, expr, params)?,
                    ZeroHopOperand::Star => unreachable!("keys never hold Star"),
                };
                scratch.group_keys.push(GroupKey::new(&val));
                scratch.key_vals.push(val);
            }
            if let Some(idx) = groups.get_index_of(scratch.group_keys.as_slice()) {
                return Ok(groups[idx].1.as_mut_slice());
            }
            let map_slots = groups.len();
            let gk = scratch.group_keys.clone();
            retained.add_group_landing(
                graph,
                map_slots,
                &gk,
                scratch.key_vals.len(),
                SeatShape::of::<AggAccum>(aggs.len()),
            )?;
            let kv = std::mem::replace(&mut scratch.key_vals, Vec::with_capacity(keys.len()));
            let new_accs: Vec<AggAccum> = aggs.iter().map(ZeroHopAgg::new_accum).collect();
            Ok(groups.entry(gk).or_insert((kv, new_accs)).1.as_mut_slice())
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn eval_surviving_batch(
    ctx: ExecCtx<'_>,
    var_name: Option<&str>,
    keys: &[ZeroHopOperand<'_>],
    aggs: &[ZeroHopAgg<'_>],
    scratch: &mut WorkerScratch,
    table: &mut PartialTable,
) -> Result<()> {
    let n = scratch.surviving.len();
    if n == 0 {
        return Ok(());
    }
    table.matched = table.matched.saturating_add(n as u64);

    let graph = ctx.graph;
    let params = ctx.params;
    for (k_idx, key) in keys.iter().enumerate() {
        if let Some(prop) = key.prop_token() {
            let buf = scratch.key_bufs[k_idx].as_mut().expect("prop buf");
            graph.node_prop_batch(&scratch.surviving, prop, &mut buf[..n]);
        }
    }
    for (a_idx, agg) in aggs.iter().enumerate() {
        if let Some(prop) = agg.operand.prop_token() {
            let buf = scratch.agg_bufs[a_idx].as_mut().expect("prop buf");
            graph.node_prop_batch(&scratch.surviving, prop, &mut buf[..n]);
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
                ZeroHopOperand::NodeId => {
                    if agg.kind == AggregateKind::Count {
                        accs[a_idx].add_count(1)?;
                    } else {
                        accs[a_idx].offer_val(graph, &Value::Int(id), &mut table.retained)?;
                    }
                }
                ZeroHopOperand::Prop(_) => {
                    let val = scratch.agg_bufs[a_idx].as_mut().expect("prop buf")[i]
                        .take()
                        .unwrap_or(Value::Null);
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
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn eval_grouped_batch(
    ctx: ExecCtx<'_>,
    batch: &[NodeId],
    var_name: Option<&str>,
    filter: &mut ZeroHopFilter<'_>,
    keys: &[ZeroHopOperand<'_>],
    aggs: &[ZeroHopAgg<'_>],
    scratch: &mut WorkerScratch,
    table: &mut PartialTable,
) -> Result<()> {
    let n = filter.select_into(ctx, batch, &mut scratch.surviving)?;
    if n == 0 {
        return Ok(());
    }
    eval_surviving_batch(ctx, var_name, keys, aggs, scratch, table)
}

/// Finalize a [`PartialTable`] into a [`FoldedReturn`] and record kernel
/// engagement in test builds.
pub(super) fn finish_grouped_table(
    graph: &ExecGraph<'_>,
    output: &FoldOutput<'_>,
    table: PartialTable,
    ranks: &[Rank],
) -> Result<FoldedReturn> {
    let matched = table.matched;
    let mut out = Vec::new();
    push_finished_group_rows(
        output.items,
        ranks,
        table.storage.into_group_rows(),
        &mut out,
    )?;
    #[cfg(test)]
    super::kernels::kernel_engaged();
    Ok(finish_folded_rows(graph, output, out)?.matched(matched))
}

/// Classify `output.items` into grouping keys, aggregate accumulators, and
/// their output positions. Returns `None` when any aggregate is unsupported or
/// the projection contains no aggregates.
pub(super) fn classify_grouped_output<'a>(
    output: &'a FoldOutput<'a>,
    var_opt: Option<&SmallName>,
) -> Option<(Vec<ZeroHopOperand<'a>>, Vec<ZeroHopAgg<'a>>, Vec<Rank>)> {
    let mut keys = Vec::new();
    let mut aggs = Vec::new();
    let mut ranks = Vec::with_capacity(output.items.len());
    for item in output.items {
        if is_agg_expr(&item.expr) {
            let agg = classify_zero_hop_agg(&item.expr, var_opt)?;
            ranks.push(Rank::Agg(aggs.len()));
            aggs.push(agg);
        } else {
            ranks.push(Rank::Key(keys.len()));
            keys.push(classify_operand(&item.expr, var_opt));
        }
    }
    if aggs.is_empty() {
        return None;
    }
    Some((keys, aggs, ranks))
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
    let Some(matched) = ZeroHopMatch::admit(rows, path) else {
        return Ok(None);
    };
    let entering = matched.entering;
    let Some((keys, aggs, ranks)) = classify_grouped_output(output, matched.shape.var_opt) else {
        return Ok(None);
    };

    let exec_ctx = ExecCtx::new(graph, params);
    let Some(ParallelZeroHop {
        stream,
        scan,
        budget,
    }) = matched.prepare_parallel(exec_ctx, conjuncts, output)?
    else {
        return Ok(None);
    };
    let has_keys = !keys.is_empty();

    let final_table = if stream.is_empty() {
        PartialTable::new(graph, has_keys, &aggs)?
    } else {
        let per_worker = WorkerScratch::byte_size(&keys, &aggs).max(CHARGE_QUANTUM_BYTES);
        let fold_lane = |lane_ctx: ExecCtx<'_>, source: BatchSource<'_>| -> Result<PartialTable> {
            let mut table = PartialTable::new(lane_ctx.graph, has_keys, &aggs)?;
            let mut scratch = WorkerScratch::new(&keys, &aggs, entering)?;
            let mut filter = scan.prepare(lane_ctx)?;
            source.for_each_batch(lane_ctx.graph, |batch| {
                eval_grouped_batch(
                    lane_ctx,
                    batch,
                    scan.var_name(),
                    &mut filter,
                    &keys,
                    &aggs,
                    &mut scratch,
                    &mut table,
                )
            })?;
            Ok(table)
        };
        let coordinator = PartialTable::new(graph, has_keys, &aggs)?;
        if let Some(merged) = parallel::run_stream_parallel(
            exec_ctx,
            &stream,
            budget,
            per_worker,
            coordinator,
            |worker_ctx, source| fold_lane(worker_ctx, BatchSource::Parallel(source)),
            |acc, part| acc.merge_from(graph, aggs.len(), part),
        )? {
            merged
        } else {
            fold_lane(exec_ctx, BatchSource::Serial(&stream))?
        }
    };

    Ok(Some(finish_grouped_table(
        graph,
        output,
        final_table,
        &ranks,
    )?))
}
