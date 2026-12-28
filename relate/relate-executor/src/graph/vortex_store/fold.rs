//! The store's pushed aggregate fold (ADR-1065): [`PropStore::fold`] over
//! the row groups' encoded columns, per the executor-supplied grouping.
//!
//! The executor computes every grouping key — a property, `labels(n)`,
//! `id(n)` or an arbitrary expression — and hands the store either a dense
//! group id per row ([`GroupKeySource::Ids`]) or the key values
//! ([`GroupKeySource::Values`]); the store never evaluates Cypher. The fold
//! answers a whole row group from its statistics without decoding (`count`,
//! `count(n.k)` when the group carries no null, `min`/`max`), and otherwise
//! decodes the operand column once per group and reads the kept rows' typed
//! cells — no per-row `Value` for a count, an exact integer sum, or a
//! `min`/`max` cell (the extremum compare reads the typed buffer directly).
//! A row-count-only fold reads no column at all: it counts the caller's
//! dense group ids over the mask. The pushed predicate, when present, runs
//! through the same vectorized evaluator [`super::filter`] runs
//! ([`VortexStore::group_answer`] and the zone verdict), never a second one.
//!
//! Every answer is a [`PushedFold`] landed into the caller's seats through
//! the accumulator's own accumulation, so a tier-specific aggregate
//! evaluator never exists. A shape outside the arithmetic a column can
//! answer — a float `sum`/`avg` (whose reordered float sum would not match
//! the sequential accumulator bit for bit), a non-integer `sum` operand, an
//! integer sum outside `i64`, a distinct aggregate — declines the whole
//! batch, and the caller's decoded fold answers it; nothing lands before
//! the decline is known.

use std::collections::HashMap;
use std::sync::Arc;

use relate_core::{Result, Value};
use relate_ir::AggregateKind;

use super::column_source::{self, GroupColumn};
use super::VortexStore;
use crate::eval::bytecode::{NodeBytecode, ZoneAnswer};
use crate::eval::{extreme_offer, Extreme};
use crate::exec::chunk::{Column, ColumnData};
use crate::exec::{AggAccum, TableStorage};
use crate::graph::prop_store::{FoldRequest, GroupKeySource, PushedAgg};
use crate::graph::{PropStore, PushedFold};
use crate::group_key::GroupKey;

/// Whether a row group's kept rows form one ascending contiguous run: a
/// scan batch (a slice of the group's own rows) and a contiguous `id(n)`
/// range do, while an `id(n)` list's scattered picks and a single point do
/// not. A contiguous run reads the group's typed column once — the scan's
/// later batches of the same group hit the decode — and a scattered slice
/// reads only its requested cells ([`ColumnSource::group_cells`]), never
/// the group's every row. Both shapes answer through the same
/// accumulators.
fn contiguous_run(kept: &[(usize, usize)]) -> bool {
    kept.len() >= 2 && kept.windows(2).all(|pair| pair[1].1 == pair[0].1 + 1)
}

/// One aggregate's running answer for one group while the batch's row
/// groups fold, before anything lands.
enum GroupAcc {
    Count(u64),
    /// An all-integer operand: the exact sum and the non-null value count.
    Sum {
        sum: i128,
        n: u64,
    },
    /// The extremum over the kept non-null cells so far.
    Extreme(Option<Value>),
}

impl GroupAcc {
    fn start(agg: &PushedAgg) -> GroupAcc {
        match agg.kind {
            AggregateKind::Count => GroupAcc::Count(0),
            AggregateKind::Sum | AggregateKind::Avg => GroupAcc::Sum { sum: 0, n: 0 },
            AggregateKind::Min | AggregateKind::Max => GroupAcc::Extreme(None),
            _ => unreachable!("the fold admits only count/sum/avg/min/max"),
        }
    }
}

/// One row group's fold pass: the batch's snapshot, the caller's dense group
/// ids, the aggregates-per-group count and the flat seat table, plus the one
/// group and aggregate under fold.
struct FoldGroup<'a> {
    parts: &'a column_source::Parts,
    dense: &'a [u32],
    agg_count: usize,
    results: &'a mut [GroupAcc],
    part: usize,
    group: usize,
    kept: &'a [(usize, usize)],
    whole_group: bool,
    agg: &'a PushedAgg,
    operand: Option<&'a str>,
    agg_index: usize,
}

impl VortexStore {
    /// [`super::PropStore::fold`]: the pushed aggregate fold over the masked
    /// rows of the request, per the caller's grouping. `Ok(false)` declines
    /// — a delta row, a row outside the parts, a shape the column arithmetic
    /// does not answer — and the caller's decoded fold answers.
    pub(super) fn fold_batch(&self, req: FoldRequest<'_>, sink: &mut TableStorage) -> Result<bool> {
        let FoldRequest {
            ts,
            ids,
            mask,
            pred,
            key,
            aggs,
        } = req;
        // The base columns are immutable; a delta row's committed values
        // live in the overlay, which a columnar fold cannot merge.
        if !self.serves_at(ts) || self.has_delta() {
            return Ok(false);
        }
        if aggs.is_empty()
            || aggs.iter().any(|agg| {
                !matches!(
                    agg.kind,
                    AggregateKind::Count
                        | AggregateKind::Sum
                        | AggregateKind::Avg
                        | AggregateKind::Min
                        | AggregateKind::Max
                )
            })
        {
            return Ok(false);
        }
        // Each distinct aggregate operand resolves to this store's carried
        // column once; a key the store does not carry declines the batch.
        let mut operands: Vec<Option<Arc<str>>> = Vec::with_capacity(aggs.len());
        for agg in aggs {
            match agg.kid {
                None => operands.push(None),
                Some(kid) => match self.name(kid) {
                    Some(name) if self.carries(kid) => operands.push(Some(name)),
                    _ => return Ok(false),
                },
            }
        }
        // The grouping: one dense group id per row, and — in the values
        // mode — the distinct key values in first-seen order.
        let mut dense: Vec<u32> = vec![0; ids.len()];
        let mut value_groups: Option<Vec<Vec<Value>>> = None;
        match key {
            GroupKeySource::None => {}
            GroupKeySource::Ids(slots) => {
                if slots.len() != ids.len() {
                    return Err(relate_core::Error::internal(
                        "a pushed fold's dense group ids must align with its ids",
                    ));
                }
                dense.copy_from_slice(slots);
            }
            GroupKeySource::Values(values) => {
                if values.len() != ids.len() {
                    return Err(relate_core::Error::internal(
                        "a pushed fold's key values must align with its ids",
                    ));
                }
                let mut index: HashMap<GroupKey, u32> = HashMap::new();
                let mut groups: Vec<Vec<Value>> = Vec::new();
                for (slot, value) in dense.iter_mut().zip(values) {
                    let group = match index.get(&GroupKey::new(value)) {
                        Some(&group) => group,
                        None => {
                            let group = u32::try_from(groups.len()).map_err(|_| {
                                relate_core::Error::internal(
                                    "a pushed fold's group count exceeds u32",
                                )
                            })?;
                            index.insert(GroupKey::new(value), group);
                            groups.push(vec![value.clone()]);
                            group
                        }
                    };
                    *slot = group;
                }
                value_groups = Some(groups);
            }
        }
        let group_count = match &value_groups {
            Some(groups) => groups.len(),
            None => dense
                .iter()
                .copied()
                .max()
                .map_or(0, |max| max as usize + 1),
        };
        if group_count == 0 || group_count > sink.pushed_group_bound(&value_groups) {
            return Ok(false);
        }
        // One flat seat table, `aggs.len()` slots per group: a group- or
        // row-count-sized fold must not allocate one `Vec` per group.
        let mut results: Vec<GroupAcc> = Vec::with_capacity(group_count * aggs.len());
        for _ in 0..group_count {
            results.extend(aggs.iter().map(GroupAcc::start));
        }

        let active: Vec<usize> = (0..ids.len())
            .filter(|&index| {
                mask.get(index / 64)
                    .is_some_and(|word| word & (1u64 << (index % 64)) != 0)
            })
            .collect();
        if active.is_empty() {
            return Ok(true);
        }
        let parts = self.source.snapshot();
        let located = self.source.locate(&parts, ids)?;
        if active.iter().any(|&index| located[index].is_none()) {
            return Ok(false);
        }
        // A fold whose every aggregate is a row count answers from the mask
        // and the caller's dense ids: no operand column is read, so the row
        // groups are located (a row the store does not serve still declines
        // the batch) but never bucketed or decoded — one increment per kept
        // row, no per-group allocation.
        if pred.is_none()
            && aggs
                .iter()
                .all(|agg| agg.kind == AggregateKind::Count && agg.kid.is_none())
        {
            for &index in &active {
                let base = dense[index] as usize * aggs.len();
                for acc in &mut results[base..base + aggs.len()] {
                    let GroupAcc::Count(count) = acc else {
                        unreachable!("a count-only fold's seat is a count")
                    };
                    *count = count
                        .checked_add(1)
                        .ok_or_else(|| relate_core::Error::internal("a pushed count overflows"))?;
                }
            }
            return self.land(&results, aggs, sink, &value_groups);
        }
        let groups = column_source::bucket_rows(&located, active.into_iter());
        let pred_keys = match pred {
            Some((pred, _)) => match self.pred_keys(pred) {
                Some(keys) => Some(keys),
                None => return Ok(false),
            },
            None => None,
        };
        for ((part, group), rows) in groups {
            let Some(kept) =
                self.kept_rows(&parts, part, group, &rows, pred, pred_keys.as_deref())?
            else {
                return Ok(false);
            };
            if kept.is_empty() {
                continue;
            }
            // The statistics shortcut is only sound when the kept rows are
            // the whole row group AND they are one query group's rows: a
            // zone bound is over every row of the row group, never over a
            // row group's slice belonging to one grouping key.
            let group_rows = self.source.group_rows(&parts, part, group)?;
            let whole_group = kept.len() == group_rows
                && kept
                    .iter()
                    .all(|&(index, _)| dense[index] == dense[kept[0].0]);
            for (agg_index, agg) in aggs.iter().enumerate() {
                let fold = FoldGroup {
                    parts: &parts,
                    dense: &dense,
                    agg_count: aggs.len(),
                    results: &mut results,
                    part,
                    group,
                    kept: &kept,
                    whole_group,
                    agg,
                    operand: operands[agg_index].as_deref(),
                    agg_index,
                };
                if !self.fold_group(fold)? {
                    return Ok(false);
                }
            }
        }
        self.land(&results, aggs, sink, &value_groups)
    }

    /// One row group's kept rows — the `(batch row, kept)` pairs the
    /// predicate admits. `Ok(None)` declines: a predicate the zone map
    /// cannot settle and the vectorized evaluator does not answer leaves the
    /// batch to the decoded fold.
    fn kept_rows(
        &self,
        parts: &column_source::Parts,
        part: usize,
        group: usize,
        rows: &[(usize, usize)],
        pred: Option<(&NodeBytecode, &[Value])>,
        pred_keys: Option<&[(u32, Arc<str>)]>,
    ) -> Result<Option<Vec<(usize, usize)>>> {
        let Some((pred, consts)) = pred else {
            return Ok(Some(rows.to_vec()));
        };
        let keys = pred_keys.expect("the predicate's keys resolve beside its presence");
        let group_rows = self.source.group_rows(parts, part, group)?;
        let answer = pred.zone_verdict(consts, |slot| {
            self.group_zone(parts, part, group, group_rows, keys, slot)
        })?;
        match answer {
            Some(ZoneAnswer::NoRow) => {
                self.source.note_pruned_group();
                Ok(Some(Vec::new()))
            }
            Some(ZoneAnswer::EveryRow) => Ok(Some(rows.to_vec())),
            Some(ZoneAnswer::Mixed) => {
                let Some(answer) = self.group_answer(parts, part, group, keys, pred, consts)?
                else {
                    return Ok(None);
                };
                self.source
                    .note_group_answer(answer.kernels, answer.settled.len());
                Ok(Some(
                    rows.iter()
                        .copied()
                        .filter(|&(_, row)| answer.keep.value(row))
                        .collect(),
                ))
            }
            None => Ok(None),
        }
    }

    /// Fold one aggregate over one row group's kept rows into
    /// [`FoldGroup::results`]. `Ok(false)` declines the whole batch before
    /// anything lands.
    fn fold_group(&self, fold: FoldGroup<'_>) -> Result<bool> {
        let FoldGroup {
            parts,
            dense,
            agg_count,
            results,
            part,
            group,
            kept,
            whole_group,
            agg,
            operand,
            agg_index,
        } = fold;
        // The row's seat: its dense group's slot for this aggregate in the
        // flat `aggs.len()`-per-group table.
        macro_rules! seat {
            ($index:expr, $variant:ident) => {
                match &mut results[dense[$index] as usize * agg_count + agg_index] {
                    GroupAcc::$variant(inner) => inner,
                    _ => unreachable!("a pushed fold's seat matches its aggregate kind"),
                }
            };
        }
        // A whole group or a contiguous slice of it reads the typed column;
        // a scattered slice reads only its requested cells.
        let typed_column = whole_group || contiguous_run(kept);
        match agg.kind {
            AggregateKind::Count => {
                let Some(operand) = operand else {
                    // `count(*)` / `count(n)` / `count(id(n))`: every kept row.
                    for &(index, _) in kept {
                        let count = seat!(index, Count);
                        *count = count.checked_add(1).ok_or_else(|| {
                            relate_core::Error::internal("a pushed count overflows")
                        })?;
                    }
                    return Ok(true);
                };
                // A whole group with no null answers from its statistics; a
                // partial group is never answered from them, so it decodes no
                // zone table — the whole column's statistics are the one
                // per-statement cost a small scattered batch must not pay.
                if whole_group {
                    if let Some(zone) =
                        self.source
                            .zone_in(parts, part, agg_kid(agg), operand, group)?
                    {
                        if zone.null_count == 0 {
                            for &(index, _) in kept {
                                let count = seat!(index, Count);
                                *count = count.checked_add(1).ok_or_else(|| {
                                    relate_core::Error::internal("a pushed count overflows")
                                })?;
                            }
                            return Ok(true);
                        }
                    }
                }
                if typed_column {
                    let Some(column) =
                        self.operand_column(parts, part, group, agg_kid(agg), operand)?
                    else {
                        return Ok(false);
                    };
                    for &(index, row) in kept {
                        if column.is_null(row) {
                            continue;
                        }
                        let count = seat!(index, Count);
                        *count = count.checked_add(1).ok_or_else(|| {
                            relate_core::Error::internal("a pushed count overflows")
                        })?;
                    }
                    return Ok(true);
                }
                let Some(cells) =
                    self.kept_cells(parts, part, group, agg_kid(agg), operand, kept)?
                else {
                    return Ok(false);
                };
                for (&(index, _), cell) in kept.iter().zip(cells) {
                    if cell.is_none() {
                        continue;
                    }
                    let count = seat!(index, Count);
                    *count = count
                        .checked_add(1)
                        .ok_or_else(|| relate_core::Error::internal("a pushed count overflows"))?;
                }
                Ok(true)
            }
            AggregateKind::Sum | AggregateKind::Avg => {
                let Some(operand) = operand else {
                    return Ok(false);
                };
                // Only an all-integer operand answers: the exact sum keeps the
                // sequential accumulator's integer arithmetic and its exact
                // divided average, where a reordered float sum would not match
                // it bit for bit. A partial group reads only its kept cells.
                let mut add = |index: usize, value: i64| -> Result<()> {
                    let GroupAcc::Sum { sum, n } =
                        &mut results[dense[index] as usize * agg_count + agg_index]
                    else {
                        unreachable!("a pushed fold's seat matches its aggregate kind")
                    };
                    *sum += i128::from(value);
                    *n = n
                        .checked_add(1)
                        .ok_or_else(|| relate_core::Error::internal("a pushed sum overflows"))?;
                    Ok(())
                };
                if typed_column {
                    let Some(column) =
                        self.operand_column(parts, part, group, agg_kid(agg), operand)?
                    else {
                        return Ok(false);
                    };
                    let ColumnData::Int(cells) = column.data() else {
                        return Ok(false);
                    };
                    for &(index, row) in kept {
                        if column.is_null(row) {
                            continue;
                        }
                        add(index, cells[row])?;
                    }
                    return Ok(true);
                }
                let Some(cells) =
                    self.kept_cells(parts, part, group, agg_kid(agg), operand, kept)?
                else {
                    return Ok(false);
                };
                for (&(index, _), cell) in kept.iter().zip(cells) {
                    match cell {
                        None => {}
                        Some(Value::Int(value)) => add(index, value)?,
                        // A float, string or other operand group leaves the
                        // exact arithmetic; the decoded fold answers it.
                        Some(_) => return Ok(false),
                    }
                }
                Ok(true)
            }
            AggregateKind::Min | AggregateKind::Max => {
                let Some(operand) = operand else {
                    return Ok(false);
                };
                let min = agg.kind == AggregateKind::Min;
                let extreme = if min { Extreme::Min } else { Extreme::Max };
                // A whole group answers from its statistics unless the
                // column carries no bound there (an all-null group, a
                // NaN-bearing float); a partial group decodes the column
                // once and walks its kept cells.
                if whole_group {
                    if let Some(zone) =
                        self.source
                            .zone_in(parts, part, agg_kid(agg), operand, group)?
                    {
                        // The writer's float bound is not Cypher's ordering
                        // (a NaN sorts past infinity there and is excluded
                        // from the stored bound), so only the exactly
                        // ordered kinds answer from statistics.
                        let bound = (if min { zone.min } else { zone.max }).filter(|bound| {
                            matches!(bound, Value::Int(_) | Value::String(_) | Value::Bool(_))
                        });
                        if let Some(bound) = bound {
                            for &(index, _) in kept {
                                let best = seat!(index, Extreme);
                                extreme_offer(best, extreme, bound.clone(), Value::order_by_cmp);
                            }
                            return Ok(true);
                        }
                        if zone.null_count == kept.len() as u64 {
                            // Every cell of the group is null: no value.
                            return Ok(true);
                        }
                    }
                }
                if typed_column {
                    // The kept cells read from the column's own typed buffer —
                    // never `Column::value_at` — so a folded extremum builds no
                    // property value beyond the group's one landed answer.
                    let Some(column) =
                        self.operand_column(parts, part, group, agg_kid(agg), operand)?
                    else {
                        return Ok(false);
                    };
                    for &(index, row) in kept {
                        if column.is_null(row) {
                            continue;
                        }
                        let value = match column.data() {
                            ColumnData::Int(cells) => Value::Int(cells[row]),
                            ColumnData::Float(cells) => Value::Float(cells[row]),
                            ColumnData::Bool(cells) => Value::Bool(cells[row]),
                            ColumnData::Utf8(cells) => Value::String(Arc::clone(&cells[row])),
                            ColumnData::Value(values) => values[row].clone(),
                        };
                        let best = seat!(index, Extreme);
                        extreme_offer(best, extreme, value, Value::order_by_cmp);
                    }
                    return Ok(true);
                }
                let Some(cells) =
                    self.kept_cells(parts, part, group, agg_kid(agg), operand, kept)?
                else {
                    return Ok(false);
                };
                for (&(index, _), cell) in kept.iter().zip(cells) {
                    let Some(value) = cell else {
                        continue;
                    };
                    let best = seat!(index, Extreme);
                    extreme_offer(best, extreme, value, Value::order_by_cmp);
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// A partial row group's kept operand cells: the group's chunk read once
    /// and only the kept rows' cells materialized ([`ColumnSource::group_cells`]),
    /// never the group's whole typed column — the batch-read rule the `id(n)`
    /// list probes pin.
    fn kept_cells(
        &self,
        parts: &column_source::Parts,
        part: usize,
        group: usize,
        kid: u32,
        name: &str,
        kept: &[(usize, usize)],
    ) -> Result<Option<Vec<Option<Value>>>> {
        let rows: Vec<usize> = kept.iter().map(|&(_, row)| row).collect();
        self.source
            .group_cells(parts, part, group, GroupColumn::Key(kid, name), &rows)
    }

    /// One aggregate operand's decoded column for a whole row group.
    fn operand_column(
        &self,
        parts: &column_source::Parts,
        part: usize,
        group: usize,
        kid: u32,
        name: &str,
    ) -> Result<Option<Arc<Column>>> {
        self.source
            .column_in(parts, part, group, GroupColumn::Key(kid, name))
    }

    /// Land every group's answer into the caller's seats. The seats'
    /// existence is proven for all groups first, so a decline leaves the
    /// sink untouched.
    fn land(
        &self,
        results: &[GroupAcc],
        aggs: &[PushedAgg],
        sink: &mut TableStorage,
        value_groups: &Option<Vec<Vec<Value>>>,
    ) -> Result<bool> {
        let group_count = results.len() / aggs.len();
        let present: Vec<bool> = match value_groups {
            Some(groups) => groups
                .iter()
                .map(|keys| sink.pushed_has_value(keys))
                .collect(),
            None => (0..group_count)
                .map(|group| sink.pushed_has_group(group as u32))
                .collect(),
        };
        if present.iter().any(|&present| !present) {
            return Ok(false);
        }
        for (group, accs) in results.chunks(aggs.len()).enumerate() {
            let seats = match value_groups {
                Some(groups) => sink.pushed_value_seats(&groups[group]),
                None => sink.pushed_group_seats(group as u32),
            };
            let Some(seats) = seats else {
                return Ok(false);
            };
            if seats.len() != aggs.len() {
                return Err(relate_core::Error::internal(
                    "a pushed fold's seats do not align with its aggregates",
                ));
            }
            for ((seat, acc), agg) in seats.iter_mut().zip(accs).zip(aggs) {
                let fold = match acc {
                    GroupAcc::Count(count) => PushedFold::Count(*count),
                    GroupAcc::Sum { sum, n } => {
                        if *n == 0 {
                            continue;
                        }
                        let sum = i64::try_from(*sum).map_err(|_| {
                            relate_core::Error::internal("a pushed integer sum left the i64 range")
                        })?;
                        PushedFold::ExactSum { sum, n: *n }
                    }
                    GroupAcc::Extreme(Some(value)) => PushedFold::Extreme {
                        min: agg.kind == AggregateKind::Min,
                        value: value.clone(),
                    },
                    GroupAcc::Extreme(None) => continue,
                };
                seat.land_pushed(&fold)?;
            }
        }
        Ok(true)
    }
}

/// The raw interned id of an aggregate's operand column (present whenever
/// its `Some` operand was resolved).
fn agg_kid(agg: &PushedAgg) -> u32 {
    agg.kid
        .expect("the operand name resolved only for a kid-bearing aggregate")
        .raw()
}

impl TableStorage {
    /// The greatest group count the sink can land: one for an ungrouped seat
    /// table, the opened groups for a grouped one — and zero for the values
    /// mode over an ungrouped seat, which has no keyed groups to land.
    pub(crate) fn pushed_group_bound(&self, value_groups: &Option<Vec<Vec<Value>>>) -> usize {
        match self {
            Self::Ungrouped(_) => usize::from(value_groups.is_none()),
            Self::Grouped { groups, .. } => groups.len(),
        }
    }

    /// Whether the sink holds the dense group `group`.
    pub(crate) fn pushed_has_group(&self, group: u32) -> bool {
        match self {
            Self::Ungrouped(_) => group == 0,
            Self::Grouped { groups, .. } => (group as usize) < groups.len(),
        }
    }

    /// The accumulator seats of a dense group — `None` when the caller did
    /// not open it.
    pub(crate) fn pushed_group_seats(&mut self, group: u32) -> Option<&mut [AggAccum]> {
        match self {
            Self::Ungrouped(accs) => (group == 0).then_some(accs.as_mut_slice()),
            Self::Grouped { groups, .. } => groups
                .get_index_mut(group as usize)
                .map(|(_, (_, accs))| accs.as_mut_slice()),
        }
    }

    /// Whether the sink holds the group keyed by `key_vals`.
    pub(crate) fn pushed_has_value(&self, key_vals: &[Value]) -> bool {
        self.pushed_group_index(key_vals).is_some()
    }

    /// The accumulator seats of the group keyed by `key_vals`, through the
    /// sink's own canonical equivalence index — `None` when the caller did
    /// not open it.
    pub(crate) fn pushed_value_seats(&mut self, key_vals: &[Value]) -> Option<&mut [AggAccum]> {
        let group = self.pushed_group_index(key_vals)?;
        self.pushed_group_seats(u32::try_from(group).ok()?)
    }

    /// The index of the group keyed by `key_vals`: the sink's scalar index
    /// for a single-key group, else the keyed map probe — the same
    /// equivalence policy every grouped landing reads, never a second one.
    fn pushed_group_index(&self, key_vals: &[Value]) -> Option<usize> {
        let Self::Grouped { groups, scalar_idx } = self else {
            return None;
        };
        if key_vals.len() == 1 {
            if let Some(index) = scalar_idx
                .as_ref()
                .and_then(|index| index.get(&key_vals[0]))
            {
                return Some(index);
            }
        }
        let keys: Vec<GroupKey> = key_vals.iter().map(GroupKey::new).collect();
        groups.get_index_of(keys.as_slice())
    }
}
