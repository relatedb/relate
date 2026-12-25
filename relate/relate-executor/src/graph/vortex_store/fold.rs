//! The store's pushed aggregate fold (ADR-0734): [`PropStore::fold`] over
//! the row groups' encoded columns, per the executor-supplied grouping.
//!
//! The executor computes every grouping key — a property, `labels(n)`,
//! `id(n)` or an arbitrary expression — and hands the store either a dense
//! group id per row ([`GroupKeySource::Ids`]) or the key values
//! ([`GroupKeySource::Values`]); the store never evaluates Cypher. The fold
//! answers a whole row group from its statistics without decoding (`count`,
//! `count(n.k)` when the group carries no null, `min`/`max`), and otherwise
//! decodes the operand column once per group and reads the kept rows' typed
//! cells — no per-row `Value` for a count or an exact integer sum. The
//! pushed predicate, when present, runs through the same vectorized
//! evaluator [`super::filter`] runs ([`VortexStore::group_answer`] and the
//! zone verdict), never a second one.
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

use relate_core::{NodeId, Result, Value};
use relate_ir::AggregateKind;

use super::column_source::{self, GroupColumn};
use super::VortexStore;
use crate::eval::bytecode::{NodeBytecode, ZoneAnswer};
use crate::eval::{extreme_offer, Extreme};
use crate::exec::chunk::{Column, ColumnData};
use crate::exec::{AggAccum, TableStorage};
use crate::graph::prop_store::{GroupKeySource, PushedAgg};
use crate::graph::{PropStore, PushedFold};
use crate::group_key::GroupKey;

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

impl VortexStore {
    /// [`super::PropStore::fold`]: the pushed aggregate fold over the masked
    /// rows of `ids`, per the caller's grouping. `Ok(false)` declines — a
    /// delta row, a row outside the parts, a shape the column arithmetic
    /// does not answer — and the caller's decoded fold answers.
    #[expect(clippy::too_many_arguments, reason = "the seam's folded shape")]
    pub(super) fn fold_batch(
        &self,
        ts: u64,
        ids: &[NodeId],
        mask: &[u64],
        pred: Option<(&NodeBytecode, &[Value])>,
        key: GroupKeySource<'_>,
        aggs: &[PushedAgg],
        sink: &mut TableStorage,
    ) -> Result<bool> {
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
        let mut results: Vec<Vec<GroupAcc>> = (0..group_count)
            .map(|_| aggs.iter().map(GroupAcc::start).collect())
            .collect();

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
                if !self.fold_group(
                    &parts,
                    part,
                    group,
                    &kept,
                    whole_group,
                    &dense,
                    agg,
                    operands[agg_index].as_deref(),
                    agg_index,
                    &mut results,
                )? {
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

    /// Fold one aggregate over one row group's kept rows into `results`.
    /// `Ok(false)` declines the whole batch before anything lands.
    #[expect(clippy::too_many_arguments, reason = "one row group's fold state")]
    fn fold_group(
        &self,
        parts: &column_source::Parts,
        part: usize,
        group: usize,
        kept: &[(usize, usize)],
        whole_group: bool,
        dense: &[u32],
        agg: &PushedAgg,
        operand: Option<&str>,
        agg_index: usize,
        results: &mut [Vec<GroupAcc>],
    ) -> Result<bool> {
        // The row's seat: its dense group's slot for this aggregate.
        macro_rules! seat {
            ($index:expr, $variant:ident) => {
                match &mut results[dense[$index] as usize][agg_index] {
                    GroupAcc::$variant(inner) => inner,
                    _ => unreachable!("a pushed fold's seat matches its aggregate kind"),
                }
            };
        }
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
                // A whole group with no null answers from its statistics;
                // any other shape decodes the cell column once.
                let zone = self
                    .source
                    .zone_in(parts, part, agg_kid(agg), operand, group)?;
                if whole_group && zone.as_ref().is_some_and(|z| z.null_count == 0) {
                    for &(index, _) in kept {
                        let count = seat!(index, Count);
                        *count = count.checked_add(1).ok_or_else(|| {
                            relate_core::Error::internal("a pushed count overflows")
                        })?;
                    }
                    return Ok(true);
                }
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
                let Some(column) =
                    self.operand_column(parts, part, group, agg_kid(agg), operand)?
                else {
                    return Ok(false);
                };
                // Only an all-integer operand group answers: the exact sum
                // keeps the sequential accumulator's integer arithmetic and
                // its exact divided average, where a reordered float sum
                // would not match it bit for bit.
                let ColumnData::Int(cells) = column.data() else {
                    return Ok(false);
                };
                for &(index, row) in kept {
                    if column.is_null(row) {
                        continue;
                    }
                    let GroupAcc::Sum { sum, n } = &mut results[dense[index] as usize][agg_index]
                    else {
                        unreachable!("a pushed fold's seat matches its aggregate kind")
                    };
                    *sum += i128::from(cells[row]);
                    *n = n
                        .checked_add(1)
                        .ok_or_else(|| relate_core::Error::internal("a pushed sum overflows"))?;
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
                let Some(column) =
                    self.operand_column(parts, part, group, agg_kid(agg), operand)?
                else {
                    return Ok(false);
                };
                for &(index, row) in kept {
                    if column.is_null(row) {
                        continue;
                    }
                    let best = seat!(index, Extreme);
                    extreme_offer(best, extreme, column.value_at(row), Value::order_by_cmp);
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// One aggregate operand's decoded column for a row group.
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
        results: &[Vec<GroupAcc>],
        aggs: &[PushedAgg],
        sink: &mut TableStorage,
        value_groups: &Option<Vec<Vec<Value>>>,
    ) -> Result<bool> {
        let present: Vec<bool> = match value_groups {
            Some(groups) => groups
                .iter()
                .map(|keys| sink.pushed_has_value(keys))
                .collect(),
            None => (0..results.len())
                .map(|group| sink.pushed_has_group(group as u32))
                .collect(),
        };
        if present.iter().any(|&present| !present) {
            return Ok(false);
        }
        for (group, accs) in results.iter().enumerate() {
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
