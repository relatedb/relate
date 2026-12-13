//! Physical plan execution engine (ADR-0914).

use std::collections::BTreeMap;

use relate_core::{Error, QueryClockGuard, Result, Value};

use super::plan::{PhysicalOp, PhysicalPlan, SlotValue};
use crate::consumer::{BatchFlow, StreamSink, BATCH_ROWS};
use crate::ctx::ExecCtx;
use crate::eval::MembershipIndexGuard;
use crate::exec::QueryResult;
use crate::graph::QueryStats;
use crate::overlay::ExecGraph;

/// Execute a read-only physical plan over `view`.
pub(crate) fn execute_physical_read(
    view: &ExecGraph<'_>,
    plan: &PhysicalPlan,
    params: &BTreeMap<String, Value>,
    sink: Option<&mut StreamSink<'_>>,
) -> Result<QueryResult> {
    debug_assert!(view.has_no_pending_writes());
    view.check_cancelled()?;
    for name in plan.pattern_prop_params.iter() {
        let val = params
            .get(name.as_ref())
            .ok_or_else(|| Error::parameters_missing([name.as_ref()]))?;
        crate::props::check_property_value(val)?;
    }
    let _clock = QueryClockGuard::within(view.transaction_clock());
    let _membership_index = MembershipIndexGuard::enter();

    if let Some(sink) = sink {
        sink.columns(&plan.columns)?;
        let mut batch = Vec::new();
        let mut on_row = |row: Vec<Value>| -> Result<BatchFlow> {
            batch.push(row);
            if batch.len() >= BATCH_ROWS {
                view.check_cancelled()?;
                let chunk = std::mem::take(&mut batch);
                view.check_result_expansion(&chunk)?;
                if matches!(sink.batch(chunk)?, BatchFlow::Stop) {
                    return Err(Error::cancelled());
                }
            }
            Ok(BatchFlow::Continue)
        };
        emit_rows(&plan.root, view, params, &mut on_row)?;
        if !batch.is_empty() {
            view.check_cancelled()?;
            view.check_result_expansion(&batch)?;
            if matches!(sink.batch(batch)?, BatchFlow::Stop) {
                return Err(Error::cancelled());
            }
        }
        let result = QueryResult::new(plan.columns.to_vec(), Vec::new(), QueryStats::default());
        crate::exec::finish_statement(result, view, false)
    } else {
        let mut rows = Vec::new();
        let mut retained = view.retain_bytes(0)?;
        let mut on_row = |row: Vec<Value>| -> Result<BatchFlow> {
            retained.add_row(view, &row)?;
            rows.push(row);
            Ok(BatchFlow::Continue)
        };
        emit_rows(&plan.root, view, params, &mut on_row)?;
        let result = QueryResult::new(plan.columns.to_vec(), rows, QueryStats::default());
        crate::exec::finish_statement(result, view, false)
    }
}

fn emit_rows(
    op: &PhysicalOp,
    view: &ExecGraph<'_>,
    params: &BTreeMap<String, Value>,
    on_row: &mut dyn FnMut(Vec<Value>) -> Result<BatchFlow>,
) -> Result<BatchFlow> {
    match op {
        PhysicalOp::ConstantProject { items } => {
            let mut row = Vec::with_capacity(items.len());
            for item in items.iter() {
                row.push(item.eval(view, params, &[])?);
            }
            on_row(row)
        }
        PhysicalOp::Project {
            input,
            items,
            slot_count,
        } => {
            const STACK_SLOTS: usize = 8;
            let count = *slot_count as usize;
            let mut on_slot = |f: &[SlotValue]| -> Result<BatchFlow> {
                let mut row = Vec::with_capacity(items.len());
                for item in items.iter() {
                    row.push(item.eval(view, params, f)?);
                }
                on_row(row)
            };
            if count <= STACK_SLOTS {
                let mut frame = [const { SlotValue::Empty }; STACK_SLOTS];
                emit_slots(input, view, params, &mut frame[..count], &mut on_slot)
            } else {
                let mut frame = vec![SlotValue::Empty; count];
                emit_slots(input, view, params, &mut frame, &mut on_slot)
            }
        }
        PhysicalOp::Limit { input, skip, limit } => {
            if *limit == Some(0) {
                return Ok(BatchFlow::Stop);
            }
            let mut skipped = 0;
            let mut taken = 0;
            let mut on_inner = |row: Vec<Value>| -> Result<BatchFlow> {
                if skipped < *skip {
                    skipped += 1;
                    return Ok(BatchFlow::Continue);
                }
                if let Some(lim) = limit {
                    if taken >= *lim {
                        return Ok(BatchFlow::Stop);
                    }
                }
                taken += 1;
                let flow = on_row(row)?;
                if let Some(lim) = limit {
                    if taken >= *lim {
                        return Ok(BatchFlow::Stop);
                    }
                }
                Ok(flow)
            };
            emit_rows(input, view, params, &mut on_inner)
        }
        _ => Err(Error::internal(
            "physical execution expects root operator producing rows",
        )),
    }
}

fn emit_slots(
    op: &PhysicalOp,
    view: &ExecGraph<'_>,
    params: &BTreeMap<String, Value>,
    frame: &mut [SlotValue],
    on_slot: &mut dyn FnMut(&[SlotValue]) -> Result<BatchFlow>,
) -> Result<BatchFlow> {
    match op {
        PhysicalOp::NodeScan { label, out_slot } => {
            use std::ops::ControlFlow;
            let mut stopped = false;
            let mut emit_chunk = |chunk: &[relate_core::NodeId]| -> Result<ControlFlow<()>> {
                crate::ctx::count_node_reads(chunk.len() as u64);
                for &id in chunk {
                    frame[*out_slot as usize] = SlotValue::Node(id);
                    if matches!(on_slot(frame)?, BatchFlow::Stop) {
                        stopped = true;
                        return Ok(ControlFlow::Break(()));
                    }
                }
                Ok(ControlFlow::Continue(()))
            };
            match label {
                Some(lbl) => {
                    let lid = view.base().label_id(lbl.as_ref());
                    let range = crate::graph::LabelIdRange {
                        min: None,
                        max: None,
                        direction: crate::graph::Extremum::Min,
                    };
                    view.for_each_label_chunk_in_bounds(
                        lid,
                        lbl.as_ref(),
                        range,
                        BATCH_ROWS,
                        &mut emit_chunk,
                    )?;
                }
                None => {
                    view.for_each_node_chunk(BATCH_ROWS, &mut emit_chunk)?;
                }
            }
            Ok(if stopped {
                BatchFlow::Stop
            } else {
                BatchFlow::Continue
            })
        }
        PhysicalOp::NodeIndexSeek {
            label,
            key,
            lookup,
            out_slot,
        } => {
            let val = lookup.resolve(params)?;
            if matches!(val, Value::Null) || matches!(val, Value::Float(f) if f.is_nan()) {
                return Ok(BatchFlow::Continue);
            }
            debug_assert!(view.has_no_pending_writes());
            let node_ids = view.base().lookup_single_prop_at(
                label.as_ref(),
                key.as_ref(),
                &val,
                view.snapshot_ts(),
            );
            for (idx, id) in node_ids.into_iter().enumerate() {
                if idx & 0x3ff == 0 {
                    view.check_cancelled()?;
                }
                frame[*out_slot as usize] = SlotValue::Node(id);
                if matches!(on_slot(frame)?, BatchFlow::Stop) {
                    return Ok(BatchFlow::Stop);
                }
            }
            Ok(BatchFlow::Continue)
        }
        PhysicalOp::Filter {
            input,
            slot,
            predicate,
        } => {
            let ctx = ExecCtx::new(view, params);
            let mut prepared = predicate.prepare(ctx)?;
            let mut on_inner = |f: &[SlotValue]| -> Result<BatchFlow> {
                let SlotValue::Node(nid) = f[*slot as usize] else {
                    return Ok(BatchFlow::Continue);
                };
                if prepared.admits(ctx, nid)? {
                    on_slot(f)
                } else {
                    Ok(BatchFlow::Continue)
                }
            };
            emit_slots(input, view, params, frame, &mut on_inner)
        }
        _ => Err(Error::internal(
            "physical slot execution unexpected input operator",
        )),
    }
}
