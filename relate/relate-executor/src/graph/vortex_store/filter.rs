//! The store's pushed node predicate (ADR-0726): the executor's compiled
//! [`NodeBytecode`] interpreted over a row group's **encoded** typed columns
//! through the Vortex compare kernels, with each row group first checked
//! against its zone map, so a group the predicate cannot match is never
//! decoded and a conjunct the zone map settles is never read.

use std::sync::Arc;

use relate_core::{NodeId, Result, Value};
use relate_names::PropKeyId;

use super::column_source::Parts;
use super::ctx::ReadCtx;
use super::row_group::GroupZone;
use super::VortexStore;
use crate::eval::bytecode::{GroupMask, NodeBytecode, SelectionMask, ZoneAnswer, ZoneCell};
use crate::exec::chunk::{Column, ColumnZone};
use crate::graph::PropStore;

impl VortexStore {
    /// [`super::PropStore::filter`]: evaluate `pred` over the batch's encoded
    /// group columns, answering each whole row group from its zone map first
    /// — a group the predicate cannot match, or one it matches for every
    /// row, needs no decode. `Ok(false)` declines the whole batch — a read
    /// below the snapshot, a landed delta, a key the store does not carry, a
    /// row outside its parts, or an operation the columnar interpreter does
    /// not answer — and the caller's row evaluator answers.
    pub(super) fn filter_batch(
        &self,
        ts: u64,
        ids: &[NodeId],
        pred: &NodeBytecode,
        consts: &[Value],
        mask: &mut SelectionMask,
    ) -> Result<bool> {
        // The base columns are immutable and a delta row's committed values
        // live in the overlay, so a changed store cannot answer them here.
        if !self.serves_at(ts) || self.has_delta() {
            return Ok(false);
        }
        // A one-row batch is the point read's lean shape (the same rule the
        // whole-node batch and the physical gather keep): decoding a whole
        // group for a single cell costs more than the row evaluator's point.
        if ids.len() < 2 {
            return Ok(false);
        }
        // Every key the program reads must be a column this store carries for
        // every row it serves.
        let Some(keys) = self.pred_keys(pred) else {
            return Ok(false);
        };

        let parts = self.source.snapshot();
        // A batch's one execution context: every group's zone lookup, encoded
        // answer and decoded column decodes share it.
        let mut read = ReadCtx::new();
        // A scan batch ascends, so when its first and last row fall in one
        // row group every row between them does too: the group's zone verdict
        // answers the whole batch before a single row is located (a whole
        // label's null tests settle every group this way).
        if let Some((part, group)) = super::column_source::batch_group(&parts, ids) {
            let group_rows = self.source.group_rows(&parts, part, group)?;
            let answer = pred.zone_verdict(consts, |slot| {
                self.group_zone(&parts, part, group, group_rows, &keys, slot, &mut read)
            })?;
            match answer {
                Some(ZoneAnswer::NoRow) => {
                    self.source.note_pruned_group();
                    for idx in 0..ids.len() {
                        if mask.is_set(idx) {
                            mask.clear(idx);
                        }
                    }
                    return Ok(true);
                }
                Some(ZoneAnswer::EveryRow) => return Ok(true),
                Some(ZoneAnswer::Mixed) | None => {}
            }
        }
        let located = self.source.locate(&parts, ids, &mut read)?;
        // Every active row must be located; the groups then bucket them so each
        // group decodes its columns once and answers every active row it holds.
        if mask.iter_set(ids.len()).any(|idx| located[idx].is_none()) {
            return Ok(false);
        }
        let groups = super::column_source::bucket_rows(&located, mask.iter_set(ids.len()));

        // The mask is cleared on a copy, so a decline discovered mid-batch
        // leaves the caller's mask untouched.
        let mut kept = *mask;
        for ((part, group), rows) in groups {
            let group_rows = self.source.group_rows(&parts, part, group)?;
            let answer = pred.zone_verdict(consts, |slot| {
                self.group_zone(&parts, part, group, group_rows, &keys, slot, &mut read)
            })?;
            match answer {
                // No matching row: its rows fail without a column decode.
                Some(ZoneAnswer::NoRow) => {
                    self.source.note_pruned_group();
                    for &(idx, _) in &rows {
                        kept.clear(idx);
                    }
                    continue;
                }
                // Every row matches: the group answers without a decode too.
                Some(ZoneAnswer::EveryRow) => continue,
                Some(ZoneAnswer::Mixed) => {}
                None => return Ok(false),
            }
            // The mixed group the zone could not settle: the program runs over
            // the group's encoded columns through the Vortex compare kernels,
            // and only a slot no zone fact settles is read at all.
            match self.group_answer(&parts, part, group, &keys, pred, consts, &mut read)? {
                Some(answer) => {
                    self.source
                        .note_group_answer(answer.kernels, answer.settled.len());
                    for &(idx, row) in &rows {
                        if !answer.keep.value(row) {
                            kept.clear(idx);
                        }
                    }
                }
                // The materialized path answers exactly what the kernels
                // declined: the group's typed columns and one cell walk per
                // active row.
                None => {
                    let Some(columns) =
                        self.group_columns(&parts, part, group, &keys, &mut read)?
                    else {
                        return Ok(false);
                    };
                    let mut stack = Vec::new();
                    for &(idx, row) in &rows {
                        let holds = pred.holds_cells(consts, &mut stack, |slot| {
                            columns[usize::from(slot)].value_at(row)
                        })?;
                        match holds {
                            Some(true) => {}
                            Some(false) => kept.clear(idx),
                            None => return Ok(false),
                        }
                    }
                }
            }
        }
        *mask = kept;
        Ok(true)
    }

    /// One mixed row group's predicate answer over the store's encoded group
    /// columns — the vectorized evaluator `filter` and the pushed `count(*)`
    /// fold both read their mask from, so the two can never diverge.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn group_answer(
        &self,
        parts: &Parts,
        part: usize,
        group: usize,
        keys: &[(u32, Arc<str>)],
        pred: &NodeBytecode,
        consts: &[Value],
        read: &mut ReadCtx,
    ) -> Result<Option<GroupMask>> {
        let group_rows = self.source.group_rows(parts, part, group)?;
        // The key slots' zone facts first: reading one may decode the zone
        // table through the read's context, and the encoded answer below
        // holds that context mutably, so the cells are collected ahead.
        let zones: Vec<ZoneCell> = (0..keys.len() as u16)
            .map(|slot| self.group_zone(parts, part, group, group_rows, keys, slot, read))
            .collect::<Result<_>>()?;
        let ctx = self.source.execution_ctx(parts, part, read)?;
        pred.group_mask(
            consts,
            group_rows,
            ctx,
            |slot| Ok(zones[usize::from(slot)].clone()),
            |slot| {
                let (_, name) = &keys[usize::from(slot)];
                self.source.array_in(parts, part, name, group)
            },
        )
    }

    /// One key slot's zone cell over a row group — the zone facts its column
    /// is pruned and settled on (`ZoneCell::any` for a part that carries no
    /// zone for the key).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn group_zone(
        &self,
        parts: &Parts,
        part: usize,
        group: usize,
        group_rows: usize,
        keys: &[(u32, Arc<str>)],
        slot: u16,
        read: &mut ReadCtx,
    ) -> Result<ZoneCell> {
        let (kid, name) = &keys[usize::from(slot)];
        let zone = self.source.zone_in(parts, part, *kid, name, group, read)?;
        Ok(zone.map_or_else(ZoneCell::any, |zone| zone_cell(zone, group_rows)))
    }

    /// The predicate's key slots resolved to this store's carried columns —
    /// `None` when a key was never interned or one part leaves it residual,
    /// so the store cannot answer it for every row.
    pub(super) fn pred_keys(&self, pred: &NodeBytecode) -> Option<Vec<(u32, Arc<str>)>> {
        let mut keys: Vec<(u32, Arc<str>)> = Vec::with_capacity(pred.key_slots().len());
        for (name, _) in pred.key_slots() {
            let kid = name.with_str(|text| self.key_id(text))?;
            if !self.carries(PropKeyId::from_raw(kid)) {
                return None;
            }
            let name = self.name(PropKeyId::from_raw(kid))?;
            keys.push((kid, name));
        }
        Some(keys)
    }

    /// The group's decoded typed columns — the materialized path the
    /// kernels' declined program falls back to. `None` when the part does not
    /// carry a key column.
    fn group_columns(
        &self,
        parts: &Parts,
        part: usize,
        group: usize,
        keys: &[(u32, Arc<str>)],
        read: &mut ReadCtx,
    ) -> Result<Option<Vec<Arc<Column>>>> {
        let mut columns = Vec::with_capacity(keys.len());
        for (kid, name) in keys {
            let Some(column) = self.source.column_in(
                parts,
                part,
                group,
                super::column_source::GroupColumn::Key(*kid, name),
                read,
            )?
            else {
                return Ok(None);
            };
            columns.push(column);
        }
        Ok(Some(columns))
    }
}

/// One row group's zone cell: the null and non-null presence from the group's
/// row and null counts, and the bounds only the statistics prove exact —
/// [`ColumnZone::from_stats`]'s one rule, so a float's NaN-excluding or a
/// truncated string bound never prunes.
fn zone_cell(zone: GroupZone, rows: usize) -> ZoneCell {
    let exact = ColumnZone::from_stats(zone.null_count, zone.min, zone.max);
    let (min, max) = match exact.min_max() {
        Some((min, max)) => (Some(min.clone()), Some(max.clone())),
        None => (None, None),
    };
    ZoneCell {
        null: exact.null_present(),
        non_null: zone.null_count < rows as u64,
        min,
        max,
    }
}
