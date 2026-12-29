//! The 0-hop grouped lane's pushed store fold (ADR-1065): one surviving
//! batch of a `MATCH (n) [WHERE ...] RETURN/WITH <keys>, <aggs>` fold is
//! handed to the attached store's [`PropStore::fold`] per the executor's
//! computed group slots, and the store answers the aggregate operand
//! columns per group. The lane runs this inside its per-worker batch
//! callback — the parallel lane's `run_stream_parallel` closure, the serial
//! / write-overlay lane's batch plan — so the fold parallelizes with the
//! morsels and there is no store early-answer lane ahead of the workers.
//!
//! The executor owns every Cypher decision: a grouping key that reads one
//! carried property column — the bare key, or its literal `substring`
//! slice — is read from the store's encoded column once per batch and
//! opened from a borrowed cell, so neither the key nor a row-count
//! aggregate costs a per-row point read or property `Value`; only
//! non-distinct `count`/`sum`/`avg`/`min`/`max` over a property column, a
//! row count, or the per-row key count (`size(keys(n))` /
//! `size(keys(properties(n)))` — the columns' validity plus the compact
//! residual record, which the executor reads here and the store folds) is
//! offered. A shape the store declines — a float sum, any other expression
//! operand, a write delta — falls back to the per-row offers, which answer
//! it exactly as before the pushdown. A grouped fold whose aggregates are
//! all row counts reads no operand column, so it lands the ones per
//! surviving row through the lane's own accumulators and reports no
//! `store_fold_pushed`; the key-column read is the store engagement.

use relate_core::{NodeId, Result, Value};
use relate_ir::AggregateKind;
use relate_names::{NamedToken, PropKeyId};

use crate::ctx::ExecCtx;
use crate::eval::bytecode::SelectionMask;
use crate::eval::substring_call;
use crate::exec::chunk::{Column, ColumnData};
use crate::graph::{FoldRequest, GroupKeySource, PushedAgg, PushedOperand};
use crate::overlay::ExecGraph;
use crate::store::{utf8_char_range, StrRef, ValueRef};

use super::morsel_agg::sync_group_charge;
use super::morsel_agg_types::{open_group, open_group_ref, SeatPlan};
use super::morsel_agg_zero_hop_grouped::{group_slot_for_row, PartialTable, WorkerScratch};
use super::morsel_agg_zero_hop_kinds::{column_keyed, ZeroHopAgg, ZeroHopOperand};

/// The grouped scans whose key columns were read from the attached store's
/// encoded columns since the last take — the `test-hooks` seam proving a
/// carried grouping key took the batch column path, never a per-row point
/// read or property `Value`.
#[cfg(all(feature = "vortex-store", feature = "test-hooks"))]
static GROUPED_KEY_COLUMN_READS: relate_core::atomic64::AtomicU64 =
    relate_core::atomic64::AtomicU64::new(0);

/// Take the store-read grouped-key-column count, resetting it — the
/// `test-hooks` reader.
#[cfg(all(feature = "vortex-store", feature = "test-hooks"))]
#[doc(hidden)]
pub fn take_grouped_key_column_reads() -> u64 {
    GROUPED_KEY_COLUMN_READS.swap(0, std::sync::atomic::Ordering::Relaxed)
}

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
    // The key-count operand's residual half: the compact records' keys the
    // store does not carry, read under one guard. A row without a live
    // record declines the batch (the per-row offers answer it).
    let residual: Option<Vec<u32>> = if pushed
        .iter()
        .any(|agg| matches!(agg.operand, PushedOperand::KeyCount))
    {
        match graph
            .base()
            .residual_key_counts(ts, surviving, store.as_ref())
        {
            Some(counts) => Some(counts),
            None => return Ok(false),
        }
    } else {
        None
    };
    // Every row's group slot, through the lane's own grouping policy: a
    // vacant group opens (and charges) exactly as the per-row path would.
    // An ungrouped fold has the one group: it opens that seat once instead
    // of re-opening it per row. A grouped fold whose every key reads one
    // carried property column (the bare key, or its literal `substring`
    // slice) reads the batch's key columns once from the store's encoded
    // groups and opens each row's group from a borrowed cell — no per-row
    // point read, no per-row key `Value`. Any other key shape keeps the
    // lane's own per-row key reads (the caller filled the key buffers; the
    // evaluator answers an expression key).
    let mut dense: Vec<u32> = Vec::with_capacity(surviving.len());
    let column_keys = column_keyed(keys);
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
        } else if !column_keys {
            let keys_need_row = keys.iter().any(ZeroHopOperand::needs_row);
            for (row_idx, &id) in surviving.iter().enumerate() {
                if keys_need_row {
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
        } else {
            let key_tokens: Vec<NamedToken<PropKeyId>> = keys
                .iter()
                .map(|key| {
                    key.key_prop()
                        .expect("column_keyed admits only keys reading a property")
                        .clone()
                })
                .collect();
            let Some(columns) = graph.node_scan_columns(&key_tokens, surviving)? else {
                return Ok(false);
            };
            #[cfg(all(feature = "vortex-store", feature = "test-hooks"))]
            GROUPED_KEY_COLUMN_READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut refs: Vec<ValueRef<'_>> = Vec::with_capacity(keys.len());
            for (row_idx, _) in surviving.iter().enumerate() {
                refs.clear();
                let mut uncut = false;
                for (k_idx, key) in keys.iter().enumerate() {
                    match key {
                        ZeroHopOperand::Prop(_) => refs.push(cell_ref(&columns[k_idx], row_idx)),
                        ZeroHopOperand::Substring { start, len, .. } => {
                            match substring_ref(&columns[k_idx], row_idx, *start, *len) {
                                Some(cell) => refs.push(cell),
                                // A non-string cell is the builtin's to answer:
                                // materialize the row's keys below.
                                None => {
                                    uncut = true;
                                    break;
                                }
                            }
                        }
                        _ => unreachable!("key_prop admitted only Prop and Substring keys"),
                    }
                }
                let seat = SeatPlan {
                    count: aggs.len(),
                    make: || aggs.iter().map(ZeroHopAgg::new_accum).collect(),
                };
                let (groups, scalar_idx) = table
                    .storage
                    .grouped_parts()
                    .expect("a keyed fold opens into the grouped storage");
                let slot = if uncut {
                    let owned: Vec<Value> = keys
                        .iter()
                        .enumerate()
                        .map(|(k_idx, key)| key_owned(graph, &columns[k_idx], row_idx, key))
                        .collect::<Result<_>>()?;
                    open_group(
                        groups,
                        scalar_idx,
                        graph,
                        &mut table.retained,
                        &owned,
                        &mut scratch.group_keys,
                        seat,
                    )?
                } else {
                    open_group_ref(
                        groups,
                        scalar_idx,
                        graph,
                        &mut table.retained,
                        &refs,
                        &mut scratch.group_keys,
                        seat,
                    )?
                };
                dense.push(u32::try_from(slot).map_err(|_| {
                    relate_core::Error::internal("a pushed fold's group exceeds u32")
                })?);
            }
            GroupKeySource::Ids(&dense)
        };
    let mask = SelectionMask::all_set(surviving.len());
    // A row-count-only grouped fold reads no operand column: the dense slots
    // the store's key columns just produced already name every surviving
    // row's group, and that read proved each id served, so the store's own
    // fold pass would only re-locate the batch to add the same ones. The
    // counts land through the lane's own accumulators — the seat the fold's
    // count shortcut lands in. Any operand-carrying aggregate keeps the
    // pushed fold, which is the only path that answers it from the encoded
    // operand columns.
    let count_only = column_keys
        && pushed
            .iter()
            .all(|agg| matches!(agg.operand, PushedOperand::RowCount));
    let answered = if count_only {
        let super::morsel_agg_zero_hop_grouped::TableStorage::Grouped { groups, .. } =
            &mut table.storage
        else {
            unreachable!("a keyed fold opens into the grouped storage");
        };
        for &slot in &dense {
            for acc in &mut groups[slot as usize].1 {
                acc.add_count(1)?;
            }
        }
        true
    } else {
        store.fold(
            FoldRequest {
                ts,
                ids: surviving,
                mask: mask.as_slice(),
                pred: None,
                key: key_source,
                aggs: &pushed,
                residual_keys: residual.as_deref(),
            },
            &mut table.storage,
        )?
    };
    // The opened (and any landed) groups' charge lands now, whether the
    // store answered or the fallback continues over the same groups.
    sync_group_charge(&table.retained, &mut table.charge)?;
    Ok(answered)
}

/// One grouping key's cell read in place from the store's typed column —
/// the borrowed shape the single-key group probe answers without building a
/// [`Value`].
fn cell_ref(column: &Column, row: usize) -> ValueRef<'_> {
    if column.is_null(row) {
        return ValueRef::Null;
    }
    match column.data() {
        ColumnData::Int(cells) => ValueRef::Int(cells[row]),
        ColumnData::Float(cells) => ValueRef::Float(cells[row]),
        ColumnData::Bool(cells) => ValueRef::Bool(cells[row]),
        ColumnData::Utf8(cells) => ValueRef::Str(StrRef::Record(cells[row].as_bytes())),
        ColumnData::Value(cells) => ValueRef::from(&cells[row]),
    }
}

/// One `substring` key's cell: the null, the slice of the UTF-8 cell's bytes
/// (the record path's one slicing rule, [`utf8_char_range`]), or `None` for
/// a non-string cell — the builtin's rules answer that row, so the caller
/// materializes its keys.
fn substring_ref(
    column: &Column,
    row: usize,
    start: usize,
    len: Option<usize>,
) -> Option<ValueRef<'_>> {
    if column.is_null(row) {
        return Some(ValueRef::Null);
    }
    let ColumnData::Utf8(cells) = column.data() else {
        return None;
    };
    let span = len.unwrap_or(usize::MAX);
    Some(ValueRef::Str(StrRef::Record(utf8_char_range(
        cells[row].as_bytes(),
        start,
        span,
    ))))
}

/// One grouping key's owned value, for the row a `substring` key's store cell
/// cannot borrow (a non-string cell): the property's own value, or the
/// builtin's answer over it.
fn key_owned(
    graph: &ExecGraph<'_>,
    column: &Column,
    row: usize,
    key: &ZeroHopOperand<'_>,
) -> Result<Value> {
    let value = column.value_at(row);
    match key {
        ZeroHopOperand::Prop(_) => Ok(value),
        ZeroHopOperand::Substring { start, len, .. } => {
            if value.is_null() {
                return Ok(Value::Null);
            }
            let mut args = vec![
                value,
                Value::Int(i64::try_from(*start).expect("literal bound is at most i32::MAX")),
            ];
            if let Some(len) = len {
                args.push(Value::Int(
                    i64::try_from(*len).expect("literal bound is at most i32::MAX"),
                ));
            }
            substring_call(graph, args)
        }
        _ => unreachable!("key_prop admitted only Prop and Substring keys"),
    }
}

/// The batch's aggregates as the store's wire: a row count (`count(*)`,
/// `count(n)`, `count(id(n))` — an id is never null), a non-distinct
/// count/sum/avg/min/max over one carried property column, or the per-row
/// property-key count (`size(keys(n))` / `size(keys(properties(n)))`, the
/// columns' validity plus the residual record — the one expression operand
/// the encoded columns answer). `None` declines the whole batch — any other
/// expression or node operand, a distinct aggregate, or an operator this
/// lane never admits.
fn pushed_aggs(graph: &ExecGraph<'_>, aggs: &[ZeroHopAgg<'_>]) -> Option<Vec<PushedAgg>> {
    let mut pushed = Vec::with_capacity(aggs.len());
    for agg in aggs {
        let operand = match &agg.operand {
            ZeroHopOperand::Star | ZeroHopOperand::Node | ZeroHopOperand::NodeId => {
                if agg.kind != AggregateKind::Count {
                    return None;
                }
                PushedOperand::RowCount
            }
            ZeroHopOperand::Prop(prop) => PushedOperand::Column(
                prop.0
                    .with_str(|text| graph.prop_key_id_resolved(text, prop.1))?,
            ),
            ZeroHopOperand::KeysCount { .. } => PushedOperand::KeyCount,
            ZeroHopOperand::Expr(_) | ZeroHopOperand::Substring { .. } => return None,
        };
        pushed.push(PushedAgg {
            kind: agg.kind,
            operand,
        });
    }
    Some(pushed)
}
