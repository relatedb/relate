//! The 0-hop grouped lane's pushed store fold (ADR-1065): one surviving
//! batch of a `MATCH (n) [WHERE ...] RETURN/WITH <keys>, <aggs>` fold is
//! handed to the attached store's [`PropStore::fold`] per the executor's
//! computed group slots, and the store answers the aggregate operand
//! columns per group. The lane runs this inside its per-worker batch
//! callback — the parallel lane's `run_stream_parallel` closure, the serial
//! / write-overlay lane's batch plan — so the fold parallelizes with the
//! morsels and there is no store early-answer lane ahead of the workers.
//!
//! The executor owns every Cypher decision: the grouping key is evaluated
//! per row here (a property column already fetched for the batch, `id(n)`,
//! the node stub, or any expression through the evaluator), and only
//! non-distinct `count`/`sum`/`avg`/`min`/`max` over a property column (or
//! a row count) is offered. A shape the store declines — a float sum, an
//! expression operand, a write delta — falls back to the per-row offers,
//! which answer it exactly as before the pushdown.

use relate_core::{NodeId, Result};
use relate_ir::AggregateKind;

use crate::ctx::ExecCtx;
use crate::eval::bytecode::SelectionMask;
use crate::graph::{FoldRequest, GroupKeySource, PushedAgg};
use crate::overlay::ExecGraph;

use super::morsel_agg::sync_group_charge;
use super::morsel_agg_zero_hop_grouped::{group_slot_for_row, PartialTable, WorkerScratch};
use super::morsel_agg_zero_hop_kinds::{ZeroHopAgg, ZeroHopOperand};

/// Try the attached store's pushed grouped fold over one surviving batch.
/// `Ok(false)` declines — no serving store, an operand the column arithmetic
/// does not answer, or a store decline — and the caller runs its per-row
/// offers.
pub(super) fn try_push_zero_hop_fold(
    ctx: ExecCtx<'_>,
    surviving: &[NodeId],
    var_name: Option<&str>,
    keys: &[ZeroHopOperand<'_>],
    aggs: &[ZeroHopAgg<'_>],
    scratch: &mut WorkerScratch,
    table: &mut PartialTable,
) -> Result<bool> {
    // A one-row batch is the point read's lean shape (the store's filter
    // keeps the same rule).
    if surviving.len() < 2 {
        return Ok(false);
    }
    let graph = ctx.graph;
    // The store's columns hold committed state only: an uncommitted write
    // overlay's SET/REMOVE rows would read stale cells, so the batch answers
    // through the per-row offers, which read the overlay.
    if graph.has_write_overlay() {
        return Ok(false);
    }
    let ts = graph.snapshot_ts();
    let Some(store) = graph.base().serving_store(ts) else {
        return Ok(false);
    };
    let Some(pushed) = pushed_aggs(graph, aggs) else {
        return Ok(false);
    };
    // Every row's group slot, through the lane's own grouping policy: a
    // vacant group opens (and charges) exactly as the per-row path would.
    // An ungrouped fold has the one group: it opens that seat once instead
    // of re-opening it per row.
    let mut dense: Vec<u32> = Vec::with_capacity(surviving.len());
    let key_source =
        if keys.is_empty() {
            group_slot_for_row(
                graph,
                ctx.params,
                surviving[0],
                0,
                keys,
                aggs,
                scratch,
                &mut table.storage,
                &mut table.retained,
            )?;
            GroupKeySource::None
        } else {
            for (row_idx, &id) in surviving.iter().enumerate() {
                if scratch.needs_row {
                    if let Some(name) = var_name {
                        scratch.row.insert(
                            name.to_owned(),
                            crate::pattern_walk::bind_node_stub(graph, id),
                        );
                    }
                }
                let slot = group_slot_for_row(
                    graph,
                    ctx.params,
                    id,
                    row_idx,
                    keys,
                    aggs,
                    scratch,
                    &mut table.storage,
                    &mut table.retained,
                )?;
                dense.push(u32::try_from(slot).map_err(|_| {
                    relate_core::Error::internal("a pushed fold's group exceeds u32")
                })?);
            }
            GroupKeySource::Ids(&dense)
        };
    let mask = SelectionMask::all_set(surviving.len());
    let answered = store.fold(
        FoldRequest {
            ts,
            ids: surviving,
            mask: mask.as_slice(),
            pred: None,
            key: key_source,
            aggs: &pushed,
        },
        &mut table.storage,
    )?;
    // The opened (and any landed) groups' charge lands now, whether the
    // store answered or the fallback continues over the same groups.
    sync_group_charge(&table.retained, &mut table.charge)?;
    Ok(answered)
}

/// The batch's aggregates as the store's wire: a row count (`count(*)`,
/// `count(n)`, `count(id(n))` — an id is never null) or a non-distinct
/// count/sum/avg/min/max over one carried property column. `None` declines
/// the whole batch — an expression or node operand, a distinct aggregate, or
/// an operator this lane never admits.
fn pushed_aggs(graph: &ExecGraph<'_>, aggs: &[ZeroHopAgg<'_>]) -> Option<Vec<PushedAgg>> {
    let mut pushed = Vec::with_capacity(aggs.len());
    for agg in aggs {
        let kid = match &agg.operand {
            ZeroHopOperand::Star | ZeroHopOperand::Node | ZeroHopOperand::NodeId => {
                if agg.kind != AggregateKind::Count {
                    return None;
                }
                None
            }
            ZeroHopOperand::Prop(prop) => Some(
                prop.0
                    .with_str(|text| graph.prop_key_id_resolved(text, prop.1))?,
            ),
            ZeroHopOperand::Expr(_) | ZeroHopOperand::Substring { .. } => return None,
        };
        pushed.push(PushedAgg {
            kind: agg.kind,
            kid,
        });
    }
    Some(pushed)
}
