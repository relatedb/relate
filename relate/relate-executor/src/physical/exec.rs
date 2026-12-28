//! Physical plan execution engine (ADR-0914).

use std::collections::BTreeMap;

use indexmap::IndexMap;
use std::ops::ControlFlow;

use relate_core::{Error, NodeId, QueryClockGuard, Result, Value};
use relate_ir::AggregateKind;

use super::plan::{PhysicalExpr, PhysicalOp, PhysicalPlan, SlotValue};
use crate::consumer::{BatchFlow, SinkStep, StreamSink, BATCH_ROWS};
use crate::ctx::ExecCtx;
use crate::eval::bytecode::{NodeBytecode, PreparedBytecode, SelectionMask};
use crate::eval::MembershipIndexGuard;
use crate::exec::chunk::Column;
use crate::exec::{open_group, AggAccum, QueryResult, SeatPlan, SingleScalarIndex, TableStorage};
use crate::graph::{FoldRequest, GroupKeySource, PropStore, PushedAgg, PushedOperand, QueryStats};
use crate::overlay::ExecGraph;

#[cfg(test)]
thread_local! {
    /// Physical read executions that ran — the count tests' proof that a
    /// store-off statement never reaches this engine (the read route stands
    /// the store-fold plans down to the interpreter).
    static PHYSICAL_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Take the physical read executions counted on this thread since the last
/// take (test-only, [`PHYSICAL_READS`]).
#[cfg(test)]
pub(crate) fn take_physical_read_count() -> usize {
    PHYSICAL_READS.with(|count| count.replace(0))
}

/// The physical path's batched projection (ADR-1065): the plain `n.key`
/// items of a [`PhysicalOp::Project`] over an unfiltered scan chunk gathered
/// as one typed column per key — and the whole node of a `n` item read as
/// one whole-node batch per chunk — so the projection reads the chunk's
/// typed columns instead of a store read per row. Built once per statement
/// from the one [`ExecGraph::resolved_store`] check; `None` leaves every item
/// to the per-row evaluator, exactly as before the batch read.
struct BatchColumns<'a> {
    store: &'a dyn PropStore,
    ts: u64,
    /// The distinct carried keys, in column order.
    kids: Vec<relate_names::PropKeyId>,
    /// One slot per `Project` item: the [`Self::kids`] index the store answers
    /// the item with, `None` for an item the per-row evaluator answers.
    items: Vec<Option<usize>>,
    /// The slot the gathered ids were read from — the scan's node slot. A
    /// chunk from any other slot is left to the per-row evaluator.
    slot: u16,
    /// Whether the projection returns the whole node (`n`): the chunk's
    /// nodes are then read in one whole-node batch, so each row's node value
    /// is a prefetch-map hit instead of a whole-node read per row.
    nodes: bool,
    /// The current chunk's typed columns, refilled by [`Self::gather`]; empty
    /// when the store declined the chunk.
    columns: Vec<Column>,
    /// The current row's per-item cells, refilled by [`Self::row`].
    values: Vec<Option<Value>>,
}

impl<'a> BatchColumns<'a> {
    /// Resolve `items`' plain `n.key` reads against the serving store — the
    /// physical path's one `Option<&dyn PropStore>` check. `None` when no
    /// store serves, a write overlay shadows it, the projection does not sit
    /// directly on a scan chunk, or no item is a property read the store
    /// carries; an item whose key the store does not carry stays on the
    /// per-row evaluator's compact fallback.
    fn new(
        view: &ExecGraph<'_>,
        store: Option<&'a dyn PropStore>,
        input: &PhysicalOp,
        items: &[PhysicalExpr],
    ) -> Option<Self> {
        let store = store?;
        if view.has_write_overlay() {
            return None;
        }
        // A `Filter`'s selectivity is unknown before the chunk runs, so
        // gathering ahead of it can decode far more rows than it passes; its
        // survivors keep the per-row read.
        if !matches!(
            input,
            PhysicalOp::NodeScan { .. } | PhysicalOp::NodeIndexSeek { .. }
        ) {
            return None;
        }
        let mut kids: Vec<relate_names::PropKeyId> = Vec::new();
        let mut items_out: Vec<Option<usize>> = Vec::with_capacity(items.len());
        let mut slot: Option<u16> = None;
        let mut nodes = false;
        for item in items {
            let (item_slot, kid) = match item {
                PhysicalExpr::NodeProp {
                    slot: item_slot,
                    key,
                } => {
                    let kid = key
                        .0
                        .with_str(|text| view.prop_key_id_resolved(text, key.1));
                    let Some(kid) = kid.filter(|&kid| store.carries(kid)) else {
                        items_out.push(None);
                        continue;
                    };
                    (*item_slot, Some(kid))
                }
                // `RETURN n`: the whole node, read as one batch for the chunk.
                PhysicalExpr::NodeSlot(item_slot) => (*item_slot, None),
                _ => {
                    items_out.push(None);
                    continue;
                }
            };
            if slot.is_some_and(|known| known != item_slot) {
                items_out.push(None);
                continue;
            }
            slot = Some(item_slot);
            nodes |= kid.is_none();
            match kid {
                Some(kid) => {
                    let index = kids
                        .iter()
                        .position(|&known| known == kid)
                        .unwrap_or_else(|| {
                            kids.push(kid);
                            kids.len() - 1
                        });
                    items_out.push(Some(index));
                }
                None => items_out.push(None),
            }
        }
        let slot = slot?;
        Some(Self {
            store,
            ts: view.snapshot_ts(),
            kids,
            items: items_out,
            slot,
            nodes,
            columns: Vec::new(),
            values: vec![None; items.len()],
        })
    }

    /// Gather the chunk's typed columns through the store — one call for every
    /// key — and, for a whole-node item, pre-read the chunk's nodes in one
    /// whole-node batch so each row's `n` is a prefetch-map hit rather than a
    /// whole-node read per row. A chunk from another slot, a one-row chunk
    /// (the point read's lean shape, which a one-row gather would decode a
    /// whole group for) or a store decline leaves the chunk to the per-row
    /// evaluator.
    fn gather(&mut self, view: &ExecGraph<'_>, slot: u16, ids: &[NodeId]) -> Result<()> {
        self.columns.clear();
        if slot != self.slot || ids.len() < 2 {
            return Ok(());
        }
        if !self.kids.is_empty() {
            if let Some(columns) = self.store.columns(self.ts, ids, &self.kids)? {
                self.columns = columns;
            }
        }
        if self.nodes {
            view.prefetch_nodes(ids)?;
        }
        Ok(())
    }

    /// The chunk row's per-item cells, filling the reusable buffer. `None` is
    /// an item the per-row evaluator answers, including every item of a chunk
    /// the store declined; a batched null cell is `Some(Value::Null)`.
    fn row(&mut self, row: usize) -> &[Option<Value>] {
        if self.columns.is_empty() {
            self.values.fill(None);
        } else {
            for (value, item) in self.values.iter_mut().zip(&self.items) {
                *value = item.map(|column| self.columns[column].value_at(row));
            }
        }
        &self.values
    }
}

/// One emitted slot row: the frame, and — when the input gathered the chunk —
/// the row's per-item cells.
type SlotSink<'a> = dyn FnMut(&[SlotValue], Option<&[Option<Value>]>) -> Result<BatchFlow> + 'a;

/// One scan chunk visit: the scan's output slot and the chunk's ids; a
/// `ControlFlow::Break` ends the walk.
type ChunkSink<'a> = dyn FnMut(u16, &[NodeId]) -> Result<ControlFlow<()>> + 'a;

/// Execute a read-only physical plan over `view`.
pub(crate) fn execute_physical_read(
    view: &ExecGraph<'_>,
    plan: &PhysicalPlan,
    params: &BTreeMap<String, Value>,
    sink: Option<&mut StreamSink<'_>>,
) -> Result<QueryResult> {
    #[cfg(test)]
    PHYSICAL_READS.with(|count| count.set(count.get() + 1));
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
    // The statement's one property-store resolution (ADR-1065): every
    // projection below gathers its chunk through this handle, and no per-row
    // read re-resolves it.
    let store: Option<&dyn PropStore> = view.resolved_store().map(|store| &**store);

    if let Some(sink) = sink {
        let flush_at = sink.flush_threshold();
        let mut columns_sent = false;
        let mut batch = Vec::new();
        let mut on_row = |row: Vec<Value>| -> Result<BatchFlow> {
            batch.push(row);
            if batch.len() >= flush_at {
                view.check_cancelled()?;
                let chunk = std::mem::take(&mut batch);
                view.check_result_expansion(&chunk)?;
                if !columns_sent {
                    sink.columns(&plan.columns)?;
                    columns_sent = true;
                }
                match sink.batch_step(chunk)? {
                    SinkStep::Continue => {}
                    SinkStep::CapReached => return Ok(BatchFlow::Stop),
                    SinkStep::Cancelled => return Err(Error::cancelled()),
                }
            }
            Ok(BatchFlow::Continue)
        };
        emit_rows(&plan.root, view, store, params, &mut on_row)?;
        if !columns_sent {
            sink.columns(&plan.columns)?;
        }
        if !batch.is_empty() {
            view.check_cancelled()?;
            view.check_result_expansion(&batch)?;
            if matches!(sink.batch_step(batch)?, SinkStep::Cancelled) {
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
        emit_rows(&plan.root, view, store, params, &mut on_row)?;
        let result = QueryResult::new(plan.columns.to_vec(), rows, QueryStats::default());
        crate::exec::finish_statement(result, view, false)
    }
}

fn emit_rows(
    op: &PhysicalOp,
    view: &ExecGraph<'_>,
    store: Option<&dyn PropStore>,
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
            let count = *slot_count as usize;
            // A store-serving scan projection gathers the chunk's property
            // columns (ADR-1065); every other statement keeps the per-row
            // evaluator.
            match BatchColumns::new(view, store, input, items) {
                Some(mut batch) => {
                    let mut on_slot =
                        |f: &[SlotValue], values: Option<&[Option<Value>]>| -> Result<BatchFlow> {
                            let mut row = Vec::with_capacity(items.len());
                            for (index, item) in items.iter().enumerate() {
                                match values.and_then(|values| values[index].as_ref()) {
                                    Some(value) => row.push(value.clone()),
                                    None => row.push(item.eval(view, params, f)?),
                                }
                            }
                            on_row(row)
                        };
                    with_frame(count, |frame| {
                        emit_slots(input, view, params, frame, Some(&mut batch), &mut on_slot)
                    })
                }
                None => {
                    let mut on_slot =
                        |f: &[SlotValue], _values: Option<&[Option<Value>]>| -> Result<BatchFlow> {
                            let mut row = Vec::with_capacity(items.len());
                            for item in items.iter() {
                                row.push(item.eval(view, params, f)?);
                            }
                            on_row(row)
                        };
                    with_frame(count, |frame| {
                        emit_slots(input, view, params, frame, None, &mut on_slot)
                    })
                }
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
                taken += 1;
                let flow = on_row(row)?;
                if limit.is_some_and(|lim| taken >= lim) {
                    return Ok(BatchFlow::Stop);
                }
                Ok(flow)
            };
            emit_rows(input, view, store, params, &mut on_inner)
        }
        PhysicalOp::Count { input } => {
            let count = count_rows(input, view, store, params)?;
            on_row(vec![Value::Int(count)])
        }
        PhysicalOp::GroupedCount {
            input,
            key,
            key_first,
        } => {
            for (value, count) in grouped_count_rows(input, view, store, params, key)? {
                let row = if *key_first {
                    vec![value, Value::Int(count)]
                } else {
                    vec![Value::Int(count), value]
                };
                if matches!(on_row(row)?, BatchFlow::Stop) {
                    return Ok(BatchFlow::Stop);
                }
            }
            Ok(BatchFlow::Continue)
        }
        _ => Err(Error::internal(
            "physical execution expects root operator producing rows",
        )),
    }
}

/// Run `walk` over the project's slot frame: the stack frame for the small
/// fixed arities, a heap frame above them.
fn with_frame<T>(count: usize, walk: impl FnOnce(&mut [SlotValue]) -> T) -> T {
    const STACK_SLOTS: usize = 8;
    if count <= STACK_SLOTS {
        let mut frame = [const { SlotValue::Empty }; STACK_SLOTS];
        walk(&mut frame[..count])
    } else {
        let mut frame = vec![SlotValue::Empty; count];
        walk(&mut frame)
    }
}

fn emit_slots(
    op: &PhysicalOp,
    view: &ExecGraph<'_>,
    params: &BTreeMap<String, Value>,
    frame: &mut [SlotValue],
    batch: Option<&mut BatchColumns<'_>>,
    on_slot: &mut SlotSink<'_>,
) -> Result<BatchFlow> {
    match op {
        PhysicalOp::NodeScan { .. } | PhysicalOp::NodeIndexSeek { .. } => {
            scan_slots(op, view, params, frame, batch, None, on_slot)
        }
        // A `Filter` directly on a scan answers its predicate per chunk: one
        // mask pass through the executor's compiled-predicate path, so the
        // attached store prunes row groups before any decode and a decline
        // falls to the row evaluator.
        PhysicalOp::Filter {
            input, predicate, ..
        } if is_scan(input) => {
            let ctx = ExecCtx::new(view, params);
            let mut prepared = predicate.prepare(ctx)?;
            scan_slots(
                input,
                view,
                params,
                frame,
                batch,
                Some(&mut prepared),
                on_slot,
            )
        }
        PhysicalOp::Filter {
            input,
            slot,
            predicate,
        } => {
            let ctx = ExecCtx::new(view, params);
            let mut prepared = predicate.prepare(ctx)?;
            let mut on_inner =
                |f: &[SlotValue], values: Option<&[Option<Value>]>| -> Result<BatchFlow> {
                    let SlotValue::Node(nid) = f[*slot as usize] else {
                        return Ok(BatchFlow::Continue);
                    };
                    if prepared.admits(ctx, nid)? {
                        on_slot(f, values)
                    } else {
                        Ok(BatchFlow::Continue)
                    }
                };
            emit_slots(input, view, params, frame, batch, &mut on_inner)
        }
        _ => Err(Error::internal(
            "physical slot execution unexpected input operator",
        )),
    }
}

/// Whether `op` produces a scan's node chunks.
fn is_scan(op: &PhysicalOp) -> bool {
    matches!(
        op,
        PhysicalOp::NodeScan { .. } | PhysicalOp::NodeIndexSeek { .. }
    )
}

/// Stream one scan's node chunks (`BATCH_ROWS` at a time, ascending) through
/// `visit`, which receives the scan's output slot and the chunk; a `Break`
/// ends the walk. The one chunk iterator the physical scan projection and the
/// count fold share.
fn for_each_scan_chunk(
    scan: &PhysicalOp,
    view: &ExecGraph<'_>,
    params: &BTreeMap<String, Value>,
    visit: &mut ChunkSink<'_>,
) -> Result<()> {
    match scan {
        PhysicalOp::NodeScan { label, out_slot } => {
            let out = *out_slot;
            match label.as_deref() {
                Some(lbl) => {
                    let lid = view.base().label_id(lbl);
                    let range = crate::graph::LabelIdRange {
                        min: None,
                        max: None,
                        direction: crate::graph::Extremum::Min,
                    };
                    view.for_each_label_chunk_in_bounds(
                        lid,
                        lbl,
                        range,
                        BATCH_ROWS,
                        &mut |chunk: &[NodeId]| visit(out, chunk),
                    )?;
                }
                None => {
                    view.for_each_node_chunk(BATCH_ROWS, &mut |chunk: &[NodeId]| {
                        visit(out, chunk)
                    })?;
                }
            }
        }
        PhysicalOp::NodeIndexSeek {
            label,
            key,
            lookup,
            out_slot,
        } => {
            let out = *out_slot;
            let val = lookup.resolve(params)?;
            if matches!(val, Value::Null) || matches!(val, Value::Float(f) if f.is_nan()) {
                return Ok(());
            }
            debug_assert!(view.has_no_pending_writes());
            let node_ids = view.base().lookup_single_prop_at(
                label.as_ref(),
                key.as_ref(),
                &val,
                view.snapshot_ts(),
            );
            for chunk in node_ids.chunks(BATCH_ROWS) {
                if matches!(visit(out, chunk)?, ControlFlow::Break(())) {
                    return Ok(());
                }
            }
        }
        _ => {
            return Err(Error::internal(
                "physical scan execution expects a scan operator",
            ))
        }
    }
    Ok(())
}

/// Emit one scan's rows through `on_slot`. With `filter` — the compiled
/// predicate of a `Filter` sitting directly on the scan — each chunk is
/// answered in one mask pass (`PreparedBytecode::eval_batch`), so the
/// attached store's pushed filter runs over the whole chunk; the survivors
/// alone reach `on_slot`.
fn scan_slots(
    scan: &PhysicalOp,
    view: &ExecGraph<'_>,
    params: &BTreeMap<String, Value>,
    frame: &mut [SlotValue],
    mut batch: Option<&mut BatchColumns<'_>>,
    mut filter: Option<&mut PreparedBytecode<'_>>,
    on_slot: &mut SlotSink<'_>,
) -> Result<BatchFlow> {
    let mut stopped = false;
    let mut emit_chunk = |out_slot: u16, chunk: &[NodeId]| -> Result<ControlFlow<()>> {
        crate::ctx::count_node_reads(chunk.len() as u64);
        if let Some(batch) = batch.as_deref_mut() {
            batch.gather(view, out_slot, chunk)?;
        }
        let survivors = match filter.as_deref_mut() {
            Some(prepared) => {
                let ctx = ExecCtx::new(view, params);
                let mut mask = SelectionMask::all_set(chunk.len());
                prepared.eval_batch(ctx, chunk, &mut mask)?;
                Some(mask)
            }
            None => None,
        };
        for (row, &id) in chunk.iter().enumerate() {
            if survivors.is_some_and(|mask| !mask.is_set(row)) {
                continue;
            }
            view.cancel_tick()?;
            frame[out_slot as usize] = SlotValue::Node(id);
            let values = batch.as_deref_mut().map(|batch| batch.row(row));
            if matches!(on_slot(frame, values)?, BatchFlow::Stop) {
                stopped = true;
                return Ok(ControlFlow::Break(()));
            }
        }
        Ok(ControlFlow::Continue(()))
    };
    for_each_scan_chunk(scan, view, params, &mut emit_chunk)?;
    Ok(if stopped {
        BatchFlow::Stop
    } else {
        BatchFlow::Continue
    })
}

/// The row count over a count operator's input: each scan chunk folds through
/// the serving store under the filter's pushed predicate, so the store answers
/// it from its zone maps and encoded mask and materializes no property cell. A
/// store decline — or no store at all — falls to the row evaluator's compiled
/// `NodeBytecode` count, so both arms run the same program, never a second
/// evaluator.
fn count_rows(
    input: &PhysicalOp,
    view: &ExecGraph<'_>,
    store: Option<&dyn PropStore>,
    params: &BTreeMap<String, Value>,
) -> Result<i64> {
    // The count operator absorbs the filter sitting directly on its scan: the
    // predicate rides into the store's fold, and a store decline runs it
    // through the row evaluator below.
    let (scan, predicate) = match input {
        PhysicalOp::Filter {
            input, predicate, ..
        } if is_scan(input) => (input.as_ref(), Some(predicate)),
        scan if is_scan(scan) => (scan, None),
        _ => {
            return Err(Error::internal(
                "physical count expects a scan under its predicate",
            ))
        }
    };
    let ctx = ExecCtx::new(view, params);
    let mut prepared = predicate.map(|code| code.prepare(ctx)).transpose()?;
    // The fold answers the predicate only with its row-invariant bounds
    // resolved; a bound that does not resolve leaves the count to the row
    // evaluator, which surfaces the same error the interpreter would.
    let consts = match prepared.as_mut() {
        Some(prepared) => prepared.resolved_consts(ctx)?,
        None => Some(Vec::new()),
    };
    let fold_pred = predicate.zip(consts.as_deref());
    let mut total = 0i64;
    let mut fold = store.is_some() && !view.has_write_overlay() && consts.is_some();
    let mut visit = |_slot: u16, chunk: &[NodeId]| -> Result<ControlFlow<()>> {
        view.check_cancelled()?;
        crate::ctx::count_node_reads(chunk.len() as u64);
        if fold {
            if let Some(count) = fold_chunk(view, store, fold_pred, chunk)? {
                total = total.saturating_add(count);
                return Ok(ControlFlow::Continue(()));
            }
            // The store declined this chunk: the row evaluator answers the
            // rest, and the chunks already folded keep their counts.
            fold = false;
        }
        match prepared.as_mut() {
            Some(prepared) => {
                let mut mask = SelectionMask::all_set(chunk.len());
                prepared.eval_batch(ctx, chunk, &mut mask)?;
                total = total.saturating_add(mask.count_ones(chunk.len()) as i64);
            }
            None => total = total.saturating_add(chunk.len() as i64),
        }
        Ok(ControlFlow::Continue(()))
    };
    for_each_scan_chunk(scan, view, params, &mut visit)?;
    Ok(total)
}

/// The grouped row count over a grouped count operator's input: each scan
/// chunk's key values resolve the executor-side group slots (opening the
/// group and charging it through the sink's own policy), the serving store
/// folds the chunk's counts per slot, and the chunks a store decline leaves
/// count through the accumulator. The groups answer in first-seen order.
fn grouped_count_rows(
    input: &PhysicalOp,
    view: &ExecGraph<'_>,
    store: Option<&dyn PropStore>,
    params: &BTreeMap<String, Value>,
    key: &PhysicalExpr,
) -> Result<Vec<(Value, i64)>> {
    let (scan, predicate) = match input {
        PhysicalOp::Filter {
            input, predicate, ..
        } if is_scan(input) => (input.as_ref(), Some(predicate)),
        scan if is_scan(scan) => (scan, None),
        _ => {
            return Err(Error::internal(
                "physical grouped count expects a scan under its predicate",
            ))
        }
    };
    let ctx = ExecCtx::new(view, params);
    let mut prepared = predicate.map(|code| code.prepare(ctx)).transpose()?;
    let consts = match prepared.as_mut() {
        Some(prepared) => prepared.resolved_consts(ctx)?,
        None => Some(Vec::new()),
    };
    let key_token = match key {
        PhysicalExpr::NodeProp { key, .. } => Some(key.clone()),
        PhysicalExpr::NodeId(0) => None,
        _ => {
            return Err(Error::internal(
                "physical grouped count expects a property or id key",
            ))
        }
    };
    let mut fold = store.is_some() && !view.has_write_overlay() && consts.is_some();
    let ts = view.snapshot_ts();
    let mut retained = view.retain_bytes(0)?;
    let mut sink = TableStorage::Grouped {
        groups: IndexMap::new(),
        scalar_idx: Some(SingleScalarIndex::default()),
    };
    let aggs = [PushedAgg {
        kind: AggregateKind::Count,
        operand: PushedOperand::RowCount,
    }];
    let mut key_buf = vec![None; BATCH_ROWS];
    // The group opener's reusable key scratch: the row loop refills it, so an
    // existing group's probe allocates nothing.
    let mut keys_buf: Vec<crate::group_key::GroupKey> = Vec::new();
    let mut visit = |_slot: u16, chunk: &[NodeId]| -> Result<ControlFlow<()>> {
        view.check_cancelled()?;
        crate::ctx::count_node_reads(chunk.len() as u64);
        // The absorbed filter admits the chunk's rows once, through the
        // compiled program (which pushes to the serving store's own filter).
        let mut mask = SelectionMask::all_set(chunk.len());
        if let Some(prepared) = prepared.as_mut() {
            prepared.eval_batch(ctx, chunk, &mut mask)?;
        }
        if let Some(token) = &key_token {
            view.node_prop_batch(chunk, token, &mut key_buf[..chunk.len()])?;
        }
        let mut dense: Vec<u32> = vec![0; chunk.len()];
        {
            let TableStorage::Grouped { groups, scalar_idx } = &mut sink else {
                unreachable!("the grouped count builds a grouped sink")
            };
            for (row, &id) in chunk.iter().enumerate() {
                if !mask.is_set(row) {
                    continue;
                }
                let value = match &key_token {
                    Some(_) => key_buf[row].take().unwrap_or(Value::Null),
                    None => Value::Int(id),
                };
                let slot = open_group(
                    groups,
                    scalar_idx.as_mut(),
                    view,
                    &mut retained,
                    std::slice::from_ref(&value),
                    &mut keys_buf,
                    SeatPlan {
                        count: 1,
                        make: || vec![AggAccum::CountStar(0)],
                    },
                )?;
                dense[row] = u32::try_from(slot)
                    .map_err(|_| Error::internal("a grouped count's group count exceeds u32"))?;
            }
        }
        if fold {
            let answered = match store {
                Some(store) => store.fold(
                    FoldRequest {
                        ts,
                        ids: chunk,
                        mask: mask.as_slice(),
                        pred: None,
                        key: GroupKeySource::Ids(&dense),
                        aggs: &aggs,
                        residual_keys: None,
                    },
                    &mut sink,
                )?,
                None => false,
            };
            if answered {
                return Ok(ControlFlow::Continue(()));
            }
            fold = false;
        }
        let TableStorage::Grouped { groups, .. } = &mut sink else {
            unreachable!("the grouped count keeps its grouped sink")
        };
        for (row, &slot) in dense.iter().enumerate() {
            if mask.is_set(row) {
                groups[slot as usize].1[0].add_count(1)?;
            }
        }
        Ok(ControlFlow::Continue(()))
    };
    for_each_scan_chunk(scan, view, params, &mut visit)?;
    let TableStorage::Grouped { groups, .. } = sink else {
        unreachable!("the grouped count keeps its grouped sink")
    };
    groups
        .into_values()
        .map(|(mut keys, mut accs)| {
            let count = accs
                .pop()
                .and_then(|acc| acc.count_value())
                .ok_or_else(|| Error::internal("the grouped count leaves its count seat"))?;
            Ok((keys.pop().unwrap_or(Value::Null), count))
        })
        .collect()
}

/// One chunk's pushed row count: the serving store answers the compiled
/// predicate and an ungrouped `count(*)` over the chunk through its zone maps
/// and encoded mask (`PropStore::fold`), building no property value. `Ok(None)`
/// declines — no store, or one whose kernels do not answer the predicate — and
/// the caller runs the row evaluator's count.
fn fold_chunk(
    view: &ExecGraph<'_>,
    store: Option<&dyn PropStore>,
    pred: Option<(&NodeBytecode, &[Value])>,
    ids: &[NodeId],
) -> Result<Option<i64>> {
    let Some(store) = store else {
        return Ok(None);
    };
    let mut sink = TableStorage::Ungrouped(vec![AggAccum::CountStar(0)]);
    let mask = SelectionMask::all_set(ids.len());
    let aggs = [PushedAgg {
        kind: AggregateKind::Count,
        operand: PushedOperand::RowCount,
    }];
    let answered = store.fold(
        FoldRequest {
            ts: view.snapshot_ts(),
            ids,
            mask: mask.as_slice(),
            pred,
            key: GroupKeySource::None,
            aggs: &aggs,
            residual_keys: None,
        },
        &mut sink,
    )?;
    if !answered {
        return Ok(None);
    }
    let TableStorage::Ungrouped(seats) = &sink else {
        return Err(Error::internal("the count fold's sink stays ungrouped"));
    };
    seats
        .first()
        .and_then(AggAccum::count_value)
        .map(Some)
        .ok_or_else(|| Error::internal("the count fold leaves its count seat"))
}
