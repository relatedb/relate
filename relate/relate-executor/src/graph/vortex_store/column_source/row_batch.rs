//! The N-id batch read's tier primitive (ADR-1065 point 3): one chunk read per
//! touched row group, then only the requested cells' scalars — the batch
//! materializes the rows it names, never the group's row count. Split from the
//! parent beside the point read it parallels and to keep the source under the
//! file-size gate.

use std::sync::Arc;

use relate_core::{Error, NodeId, PropertyMap, Result, Value};

use super::super::ctx::ReadCtx;
use super::{group_in, part_table, ColumnSource, GroupColumn, RequestedKey};

impl ColumnSource {
    /// Each id's every requested cell, from each touched row group's chunk
    /// array once — the requested rows' scalars alone, so a batch costs the
    /// ids it names and the groups they touch, never the groups' row counts.
    /// A row no part holds — and every row of a read below the snapshot's
    /// stamp — answers `None`, and the compact record answers it. Each `Some`
    /// is aligned to `keys` order.
    pub(in crate::graph::vortex_store) fn row_reads(
        &self,
        ts: u64,
        ids: &[NodeId],
        keys: &[RequestedKey],
        read: &mut ReadCtx,
    ) -> Result<Vec<Option<Vec<Option<Value>>>>> {
        let mut out: Vec<Option<Vec<Option<Value>>>> = (0..ids.len()).map(|_| None).collect();
        if ts < self.base_ts {
            return Ok(out);
        }
        let parts = self.snapshot();
        let located = self.locate(&parts, ids, read)?;
        for ((part, group), mut members) in super::bucket_rows(&located, 0..ids.len()) {
            members.sort_unstable_by_key(|&(_, row)| row);
            let rows: Vec<usize> = members.iter().map(|&(_, row)| row).collect();
            let mut columns: Vec<Vec<Option<Value>>> = Vec::with_capacity(keys.len());
            for (kid, name) in keys {
                match self.group_cells(
                    &parts,
                    part,
                    group,
                    GroupColumn::Key(*kid, name),
                    &rows,
                    read,
                )? {
                    Some(cells) => columns.push(cells),
                    // A key the store claims for every row it serves is
                    // missing from a part it serves: a broken column, never a
                    // silent absence.
                    None => {
                        return Err(Error::storage(format!(
                            "part {part} does not carry {name:?} — a broken column"
                        )))
                    }
                }
            }
            for (position, &(index, _)) in members.iter().enumerate() {
                out[index] = Some(
                    columns
                        .iter()
                        .map(|cells| cells[position].clone())
                        .collect(),
                );
            }
        }
        Ok(out)
    }

    /// Each id's carried-key property map, built straight from the touched
    /// groups' cells — the whole-node read's lean path. Each carried key's
    /// chunk is read once per touched group and only the requested rows'
    /// cells decoded, so the batch costs the ids it names, never the groups'
    /// row counts. A row no part holds answers `None`. `Ok(None)` declines the
    /// whole batch — a carried key missing from a touched part — and the
    /// caller's `row_reads` merge answers it.
    pub(in crate::graph::vortex_store) fn node_maps(
        &self,
        ts: u64,
        ids: &[NodeId],
        carried: &[(u32, Arc<str>)],
        read: &mut ReadCtx,
    ) -> Result<Option<Vec<Option<PropertyMap>>>> {
        if ts < self.base_ts {
            return Ok(Some((0..ids.len()).map(|_| None).collect()));
        }
        let parts = self.snapshot();
        let mut out: Vec<Option<PropertyMap>> = (0..ids.len()).map(|_| None).collect();
        // The single-row read (the `properties(n)` point shape) takes no
        // bucket map or per-key column vectors: one locate, each carried key's
        // one cell, the map built straight from them.
        if let [id] = ids {
            let Some((part, group)) = group_in(&parts.tables, *id) else {
                return Ok(Some(out));
            };
            let meta = part_table(&parts.tables, part)?
                .groups()
                .get(group)
                .copied()
                .ok_or_else(|| Error::storage(format!("row group {group} is out of range")))?;
            let Some(row) = self.row_in(&parts, part, group, &meta, *id, read)? else {
                return Ok(Some(out));
            };
            let mut entries: Vec<(String, Value)> = Vec::with_capacity(carried.len());
            for (kid, name) in carried {
                match self.key_cell(&parts, part, group, *kid, name, row, read)? {
                    Some(Some(value)) => entries.push((name.to_string(), value)),
                    Some(None) => {}
                    None => return Ok(None),
                }
            }
            out[0] = Some(PropertyMap::from_entries(entries));
            return Ok(Some(out));
        }
        let located = self.locate(&parts, ids, read)?;
        for ((part, group), mut members) in super::bucket_rows(&located, 0..ids.len()) {
            members.sort_unstable_by_key(|&(_, row)| row);
            let rows: Vec<usize> = members.iter().map(|&(_, row)| row).collect();
            let mut columns: Vec<Vec<Option<Value>>> = Vec::with_capacity(carried.len());
            for (kid, name) in carried {
                match self.group_cells(
                    &parts,
                    part,
                    group,
                    GroupColumn::Key(*kid, name),
                    &rows,
                    read,
                )? {
                    Some(cells) => columns.push(cells),
                    None => return Ok(None),
                }
            }
            for (position, &(index, _)) in members.iter().enumerate() {
                // The map's own keys are the carried names' `String`s; the
                // requested cells are the present values.
                let mut entries: Vec<(String, Value)> = Vec::with_capacity(carried.len());
                for ((_, name), cells) in carried.iter().zip(&columns) {
                    if let Some(value) = cells[position].clone() {
                        entries.push((name.to_string(), value));
                    }
                }
                out[index] = Some(PropertyMap::from_entries(entries));
            }
        }
        Ok(Some(out))
    }
}
