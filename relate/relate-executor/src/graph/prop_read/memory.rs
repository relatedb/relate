//! A plain in-memory [`PropertyColumns`] (ADR-0734's extension point): the
//! seam's second implementation, used by the operator tests to prove the
//! point read, the batched read, the scan chunk with its zone, the aggregate
//! fold, the statistics build, the census and the index builders run over
//! the trait rather than over the Vortex source. A `FailingColumns` beside it
//! answers every read with a typed error, so each builder's error path is
//! exercised.

use std::sync::Arc;

use relate_core::{Error, NodeId, Result, Value};

use crate::exec::chunk::Column;
use crate::graph::prop_read::{ColumnGroup, PromotedCells, PropertyColumns, SealRow, ZoneGroup};

/// One in-memory row group: ascending ids beside one column per promoted key.
pub(crate) struct MemoryGroup {
    pub(crate) ids: Vec<NodeId>,
    pub(crate) columns: Vec<(u32, std::sync::Arc<str>, Vec<Option<Value>>)>,
}

impl MemoryGroup {
    fn column(&self, kid: u32) -> Option<&[Option<Value>]> {
        self.columns
            .iter()
            .find(|(column, _, _)| *column == kid)
            .map(|(_, _, cells)| cells.as_slice())
    }

    fn row(&self, id: NodeId) -> Option<usize> {
        self.ids.binary_search(&id).ok()
    }

    fn zone(&self, kid: u32) -> Option<crate::exec::chunk::ColumnZone> {
        let cells = self.column(kid)?;
        let values: Vec<Value> = cells
            .iter()
            .map(|cell| cell.clone().unwrap_or(Value::Null))
            .collect();
        Some(Column::from_values(&values).zone().clone())
    }

    fn typed(&self, kid: u32) -> Option<Column> {
        let cells = self.column(kid)?;
        let values: Vec<Value> = cells
            .iter()
            .map(|cell| cell.clone().unwrap_or(Value::Null))
            .collect();
        Some(Column::from_values(&values))
    }
}

/// A plain in-memory column store: the seam's non-Vortex implementation.
#[derive(Debug)]
pub(crate) struct MemoryColumns {
    groups: Vec<MemoryGroup>,
    keys: Vec<u32>,
}

impl std::fmt::Debug for MemoryGroup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryGroup")
            .field("ids", &self.ids.len())
            .finish()
    }
}

impl MemoryColumns {
    pub(crate) fn new(groups: Vec<MemoryGroup>) -> MemoryColumns {
        let mut keys: Vec<u32> = Vec::new();
        for group in &groups {
            for (kid, _, _) in &group.columns {
                if !keys.contains(kid) {
                    keys.push(*kid);
                }
            }
        }
        MemoryColumns { groups, keys }
    }

    fn locate(&self, id: NodeId) -> Option<(usize, usize)> {
        self.groups
            .iter()
            .enumerate()
            .find_map(|(group, rows)| rows.row(id).map(|row| (group, row)))
    }
}

impl PropertyColumns for MemoryColumns {
    fn point(&self, _ts: u64, id: NodeId, kid: u32) -> Result<Option<Value>> {
        let Some((group, row)) = self.locate(id) else {
            return Ok(None);
        };
        Ok(self.groups[group]
            .column(kid)
            .and_then(|cells| cells.get(row).cloned().flatten()))
    }

    fn row_keys(&self, _ts: u64, id: NodeId) -> Result<Option<PromotedCells>> {
        let Some((group, row)) = self.locate(id) else {
            return Ok(None);
        };
        Ok(Some(
            self.groups[group]
                .columns
                .iter()
                .map(|(kid, _, cells)| (*kid, cells[row].clone()))
                .collect(),
        ))
    }

    fn point_batch(
        &self,
        ts: u64,
        ids: &[NodeId],
        kid: u32,
        out: &mut [Option<Value>],
    ) -> Result<Vec<usize>> {
        let mut uncovered = Vec::new();
        for (index, &id) in ids.iter().enumerate() {
            out[index] = self.point(ts, id, kid)?;
            if out[index].is_none() {
                uncovered.push(index);
            }
        }
        Ok(uncovered)
    }

    fn column(&self, _ts: u64, ids: &[NodeId], kid: u32) -> Result<Option<Column>> {
        let mut values = Vec::with_capacity(ids.len());
        for &id in ids {
            let Some((group, row)) = self.locate(id) else {
                return Ok(None);
            };
            let Some(cells) = self.groups[group].column(kid) else {
                return Ok(None);
            };
            values.push(cells[row].clone().unwrap_or(Value::Null));
        }
        Ok(Some(Column::from_values(&values)))
    }

    fn zone_groups(
        &self,
        _ts: u64,
        ids: &[NodeId],
        kids: &[u32],
    ) -> Result<Option<Vec<ZoneGroup>>> {
        let mut buckets: Vec<(usize, Vec<usize>)> = Vec::new();
        for (index, &id) in ids.iter().enumerate() {
            let Some((group, _)) = self.locate(id) else {
                return Ok(None);
            };
            match buckets.iter_mut().find(|(known, _)| *known == group) {
                Some((_, positions)) => positions.push(index),
                None => buckets.push((group, vec![index])),
            }
        }
        let out = buckets
            .into_iter()
            .map(|(group, indices)| ZoneGroup {
                zones: kids
                    .iter()
                    .map(|&kid| self.groups[group].zone(kid))
                    .collect(),
                rows: self.groups[group].ids.len(),
                indices,
            })
            .collect();
        Ok(Some(out))
    }

    fn stream(
        &self,
        _ts: u64,
        kids: &[u32],
        visit: &mut dyn FnMut(&ColumnGroup<'_>) -> Result<()>,
    ) -> Result<()> {
        for (part, group) in self.groups.iter().enumerate() {
            let columns: Vec<(String, Column)> = group
                .columns
                .iter()
                .filter(|(kid, _, _)| kids.contains(kid))
                .filter_map(|(kid, name, _)| {
                    group.typed(*kid).map(|column| (name.to_string(), column))
                })
                .collect();
            let served = vec![true; group.ids.len()];
            visit(&ColumnGroup::new(part, &group.ids, &columns, &served))?;
        }
        Ok(())
    }

    fn keys(&self) -> Vec<u32> {
        self.keys.clone()
    }

    fn carries(&self, kid: u32) -> bool {
        self.keys.contains(&kid)
    }

    fn serves_at(&self, ts: u64) -> bool {
        ts >= 1
    }

    fn on_publication(&self, _ts: u64, _ids: &[NodeId]) {}

    fn seal(
        &self,
        _ts: u64,
        _decide: &mut dyn FnMut(NodeId, &[u32]) -> Result<SealRow>,
    ) -> Result<()> {
        Ok(())
    }

    fn retained_bytes(&self) -> u64 {
        0
    }

    fn take_pending_charge(&self) -> i64 {
        0
    }
}

/// A tier whose every read fails with a typed storage error — the failing
/// fake each builder's error path is exercised with.
#[derive(Debug)]
pub(crate) struct FailingColumns {
    keys: Vec<u32>,
}

impl FailingColumns {
    pub(crate) fn new(keys: Vec<u32>) -> Arc<FailingColumns> {
        Arc::new(FailingColumns { keys })
    }

    fn fail<T>() -> Result<T> {
        Err(Error::storage("the failing tier's read failed"))
    }
}

impl PropertyColumns for FailingColumns {
    fn point(&self, _ts: u64, _id: NodeId, _kid: u32) -> Result<Option<Value>> {
        Self::fail()
    }

    fn row_keys(&self, _ts: u64, _id: NodeId) -> Result<Option<PromotedCells>> {
        Self::fail()
    }

    fn point_batch(
        &self,
        _ts: u64,
        _ids: &[NodeId],
        _kid: u32,
        _out: &mut [Option<Value>],
    ) -> Result<Vec<usize>> {
        Self::fail()
    }

    fn column(&self, _ts: u64, _ids: &[NodeId], _kid: u32) -> Result<Option<Column>> {
        Self::fail()
    }

    fn zone_groups(
        &self,
        _ts: u64,
        _ids: &[NodeId],
        _kids: &[u32],
    ) -> Result<Option<Vec<ZoneGroup>>> {
        Self::fail()
    }

    fn stream(
        &self,
        _ts: u64,
        _kids: &[u32],
        _visit: &mut dyn FnMut(&ColumnGroup<'_>) -> Result<()>,
    ) -> Result<()> {
        Self::fail()
    }

    fn keys(&self) -> Vec<u32> {
        self.keys.clone()
    }

    fn carries(&self, _kid: u32) -> bool {
        true
    }

    fn serves_at(&self, _ts: u64) -> bool {
        true
    }

    fn on_publication(&self, _ts: u64, _ids: &[NodeId]) {}

    fn seal(
        &self,
        _ts: u64,
        _decide: &mut dyn FnMut(NodeId, &[u32]) -> Result<SealRow>,
    ) -> Result<()> {
        Self::fail()
    }

    fn retained_bytes(&self) -> u64 {
        0
    }

    fn take_pending_charge(&self) -> i64 {
        0
    }
}
