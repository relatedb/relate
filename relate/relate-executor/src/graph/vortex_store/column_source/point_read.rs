//! The point read (ADR-0734's point-read item): a node id's row is located
//! once from the group's id range — its offset from the group minimum when
//! the group is dense, else a binary search of the cached id list — and its
//! promoted cell is decoded from the addressed row alone through a row-range
//! read, never a whole group. Beside it sits the whole-node read: a row's
//! every promoted cell from one whole-row scan, so a K-key materialization
//! pays one locate and one scan. The test tallies here prove both shapes,
//! prove a K-key merge pays one locate, and prove the statement memo turns a
//! repeat into no decode.

use std::sync::Arc;

use relate_core::{Error, NodeId, Result, Value};

use super::{group_in, part_table, ColumnSource, Parts};

/// One row's promoted cells by name: the part's column name beside its value
/// (`None` for an absent cell).
pub(in crate::graph::vortex_store) type NamedCells = Vec<(Arc<str>, Option<Value>)>;

/// A restored row's address in the attached source — its part, row group and
/// the row inside that group — resolved once from the group's cached id list,
/// so a K-key merge pays the lookup once and not once per key.
pub(in crate::graph::vortex_store) struct PromotedRow {
    parts: Arc<Parts>,
    part: usize,
    group: usize,
    row: usize,
}

impl PromotedRow {
    /// Whether this part promotes `key`; a part that leaves the key residual
    /// answers it from the compact record, never from this row.
    pub(in crate::graph::vortex_store) fn carries(&self, key: &str) -> bool {
        self.parts
            .tables
            .get(self.part)
            .and_then(|table| table.as_deref())
            .is_some_and(|table| table.column_kind(key).is_some())
    }

    /// `key`'s cell at this row: the single-row range decode.
    pub(in crate::graph::vortex_store) fn value(&self, key: &str) -> Result<Option<Value>> {
        #[cfg(test)]
        note_point_row_decode();
        part_table(&self.parts.tables, self.part)?.read_row(key, self.group, self.row)
    }

    /// Every promoted cell of this row, in the part's column order: one
    /// row-range scan of the whole row (ADR-0734's whole-node item), so the
    /// K-key materialization pays one scan, never one per key.
    pub(in crate::graph::vortex_store) fn cells(&self) -> Result<NamedCells> {
        let table = part_table(&self.parts.tables, self.part)?;
        let values = table.read_row_columns(self.group, self.row)?;
        Ok(table
            .columns()
            .iter()
            .map(|(name, _)| Arc::from(name.as_str()))
            .zip(values)
            .collect())
    }
}

impl ColumnSource {
    /// The address of `id`'s row — part, row group and the row inside it —
    /// resolved once, the one locate a point read or a K-key merge pays. A
    /// dense group (its ids are its whole `id_min..=id_max` span) answers the
    /// row as the offset from `id_min` without decoding the group's id list —
    /// the decode that dominated a first read in a fresh statement; a gapped
    /// group locates through the cached id list. `None` when no part holds
    /// the id's group or the id falls in a gap of its lane. The address and
    /// the id list come from one snapshot, so a concurrent seal's swap never
    /// pairs them.
    pub(in crate::graph::vortex_store) fn locate(&self, id: NodeId) -> Result<Option<PromotedRow>> {
        let parts = self.snapshot();
        let Some((part, group)) = group_in(&parts.tables, id) else {
            return Ok(None);
        };
        let meta = part_table(&parts.tables, part)?
            .groups()
            .get(group)
            .copied()
            .ok_or_else(|| Error::storage(format!("row group {group} is out of range")))?;
        let row = if meta.dense() {
            (id - meta.id_min) as usize
        } else {
            let ids = self.group_id_list(&parts, part, group)?;
            let Ok(row) = ids.binary_search(&id) else {
                return Ok(None);
            };
            row
        };
        #[cfg(test)]
        note_point_locate();
        Ok(Some(PromotedRow {
            parts,
            part,
            group,
            row,
        }))
    }

    /// `id`'s `key` cell decoded from the addressed row alone, through the
    /// cached group id list. `None` when the source does not hold the id,
    /// holds it in a lane gap, or leaves `key` residual in its part.
    pub(in crate::graph::vortex_store) fn point(
        &self,
        id: NodeId,
        key: &str,
    ) -> Result<Option<Value>> {
        if !self.holds_key(key) {
            return Ok(None);
        }
        let Some(row) = self.locate(id)? else {
            return Ok(None);
        };
        if !row.carries(key) {
            return Ok(None);
        }
        row.value(key)
    }

    /// Every promoted cell of `id`'s row, in its part's column order — the
    /// whole-node materialization's batch path: one locate and one scan for
    /// every key the part carries. `None` when the source does not hold the
    /// id or it falls in a lane gap.
    pub(in crate::graph::vortex_store) fn row_cells(
        &self,
        id: NodeId,
    ) -> Result<Option<NamedCells>> {
        let Some(row) = self.locate(id)? else {
            return Ok(None);
        };
        Ok(Some(row.cells()?))
    }
}

// The point read's tallies (ADR-0734's point-read item): full-group
// value-column decodes, single-row decodes, and node-location resolutions.
#[cfg(test)]
thread_local! {
    static POINT_GROUP_DECODES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static POINT_ROW_DECODES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static POINT_LOCATES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The point read's tallies, in one shape the tests compare whole.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PointDecodes {
    /// Full-group value-column decodes — a cache hit decodes nothing.
    pub(super) group: u64,
    /// Single-row, single-column decodes: one per point-read memo miss.
    pub(super) row: u64,
    /// `id -> (part, group, row)` resolutions.
    pub(super) locates: u64,
    /// Promoted-column scans: one per point read, and one per whole-node
    /// read whatever its key count.
    pub(super) scans: u64,
}

/// Take (and clear) the point read's tallies.
#[cfg(test)]
pub(super) fn take_point_decodes() -> PointDecodes {
    POINT_GROUP_DECODES.with(|decodes| {
        POINT_ROW_DECODES.with(|rows| {
            POINT_LOCATES.with(|locates| PointDecodes {
                group: decodes.replace(0),
                row: rows.replace(0),
                locates: locates.replace(0),
                scans: super::super::columns::take_promoted_scans(),
            })
        })
    })
}

#[cfg(test)]
pub(super) fn note_point_group_decode() {
    POINT_GROUP_DECODES.with(|decodes| decodes.set(decodes.get() + 1));
}

#[cfg(test)]
fn note_point_row_decode() {
    POINT_ROW_DECODES.with(|decodes| decodes.set(decodes.get() + 1));
}

#[cfg(test)]
fn note_point_locate() {
    POINT_LOCATES.with(|decodes| decodes.set(decodes.get() + 1));
}
