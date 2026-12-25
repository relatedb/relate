//! The N-id batch read's tier primitive (ADR-0734 point 3): one decode per
//! touched row group of the span a batch's ids cover, projected back to each
//! id's row. Split from the parent beside the point read it parallels and to
//! keep the source under the file-size gate.

use std::sync::Arc;

use relate_core::{NodeId, PropertyMap, Result, Value};

use crate::exec::chunk::Column;

use super::{part_table, ColumnSource, Parts, RequestedKey};

impl ColumnSource {
    /// Each id's every requested cell, decoded from each touched row group
    /// once — the requested rows' span of the requested columns, located by the
    /// group's id range (or its cached id list when gapped), so an N-id batch
    /// decodes each touched row group once whatever the id order or duplicates.
    /// The decoded span is the batch's window: bounded by the rows it names,
    /// never the group's row count. A row no part holds — and every row of a
    /// read below the snapshot's stamp — answers `None`, and the compact record
    /// answers it. Each `Some` is aligned to `keys` order.
    pub(in crate::graph::vortex_store) fn row_reads(
        &self,
        ts: u64,
        ids: &[NodeId],
        keys: &[RequestedKey],
    ) -> Result<Vec<Option<Vec<Option<Value>>>>> {
        let mut out: Vec<Option<Vec<Option<Value>>>> = (0..ids.len()).map(|_| None).collect();
        if ts < self.base_ts {
            return Ok(out);
        }
        let parts = self.snapshot();
        let located = self.locate(&parts, ids)?;
        let buckets = super::bucket_rows(&located, 0..ids.len());
        for ((part, group), members) in &buckets {
            let table = part_table(&parts.tables, *part)?;
            // Each member's row inside the group, and the span they cover.
            let (mut first, mut last) = (usize::MAX, 0usize);
            for (_, row) in members {
                first = first.min(*row);
                last = last.max(*row);
            }
            let span = last - first + 1;
            // Column `j`'s cells over the span `first..+span`, read once.
            let mut columns: Vec<Vec<Option<Value>>> = Vec::with_capacity(keys.len());
            for (kid, name) in keys {
                let values = if span == 1 {
                    // A one-row span indexes the group's decoded typed buffer
                    // (the typed direct cell read), never a per-cell probe.
                    let value = match self.key_column_in(&parts, *part, *kid, name, *group)? {
                        Some(column) => super::present(column.value_at(first)),
                        None => table.read_span(name, *group, first, 1)?.pop().flatten(),
                    };
                    vec![value]
                } else {
                    // The group's whole typed column decoded once (cached), then
                    // the span's rows indexed from it — one bulk typed decode per
                    // touched group rather than a per-value span probe. The scan
                    // fallback answers a part the block reader does not.
                    match self.key_column_in(&parts, *part, *kid, name, *group)? {
                        Some(column) => (0..span)
                            .map(|offset| super::present(column.value_at(first + offset)))
                            .collect(),
                        None => table.read_span(name, *group, first, span)?,
                    }
                };
                columns.push(values);
            }
            for (index, row) in members {
                let offset = row - first;
                out[*index] = Some(
                    columns
                        .iter()
                        .map(|values| values[offset].clone())
                        .collect(),
                );
            }
        }
        Ok(out)
    }

    /// Each id's carried-key property map, built straight from the touched
    /// groups' decoded typed columns — the whole-node read's lean path. Each
    /// touched group's column for each carried key is decoded once and the
    /// row is indexed from it, so no per-row `Vec<Option<Value>>` and no key
    /// list beyond the map's own keys is built. A row no part holds answers
    /// `None`. `Ok(None)` declines the whole batch — a carried key missing
    /// from a touched part — and the caller's `row_reads` merge answers it.
    pub(in crate::graph::vortex_store) fn node_maps(
        &self,
        ts: u64,
        ids: &[NodeId],
        carried: &[(u32, Arc<str>)],
    ) -> Result<Option<Vec<Option<PropertyMap>>>> {
        if ts < self.base_ts {
            return Ok(Some((0..ids.len()).map(|_| None).collect()));
        }
        let parts = self.snapshot();
        // The whole-node probe is a stream of single-id reads, so the one-id
        // case skips the batch's bucket machinery: it resolves the group by
        // its range and answers one row, one map.
        if let [_id] = ids {
            let id = ids[0];
            let Some((part, group)) = super::group_in(&parts.tables, id) else {
                return Ok(Some(vec![None]));
            };
            let meta = part_table(&parts.tables, part)?
                .groups()
                .get(group)
                .copied()
                .ok_or_else(|| {
                    relate_core::Error::storage(format!("row group {group} is out of range"))
                })?;
            let Some(row) = self.row_in(&parts, part, group, &meta, id)? else {
                return Ok(Some(vec![None]));
            };
            return match self.row_map(&parts, part, group, row, carried)? {
                Some(map) => Ok(Some(vec![Some(map)])),
                None => Ok(None),
            };
        }
        let mut out: Vec<Option<PropertyMap>> = (0..ids.len()).map(|_| None).collect();
        let located = self.locate(&parts, ids)?;
        let buckets = super::bucket_rows(&located, 0..ids.len());
        for ((part, group), members) in &buckets {
            // Each carried key's group column, decoded once per touched group.
            let mut columns: Vec<Arc<Column>> = Vec::with_capacity(carried.len());
            for (kid, name) in carried {
                match self.key_column_in(&parts, *part, *kid, name, *group)? {
                    Some(column) => columns.push(column),
                    None => return Ok(None),
                }
            }
            for (index, row) in members {
                // The map's own keys are the carried names' `String`s; the
                // present cells index the typed buffer directly.
                let mut entries: Vec<(String, Value)> = Vec::with_capacity(carried.len());
                for ((_, name), column) in carried.iter().zip(&columns) {
                    if let Some(value) = super::present(column.value_at(*row)) {
                        entries.push((name.to_string(), value));
                    }
                }
                out[*index] = Some(PropertyMap::from_entries(entries));
            }
        }
        Ok(Some(out))
    }

    /// One located row's carried-key map, straight from the touched group's
    /// decoded typed columns — the single-id whole-node read. `Ok(None)`
    /// declines the batch on a carried key the part does not hold.
    fn row_map(
        &self,
        parts: &Parts,
        part: usize,
        group: usize,
        row: usize,
        carried: &[(u32, Arc<str>)],
    ) -> Result<Option<PropertyMap>> {
        let mut entries: Vec<(String, Value)> = Vec::with_capacity(carried.len());
        for (kid, name) in carried {
            let Some(column) = self.key_column_in(parts, part, *kid, name, group)? else {
                return Ok(None);
            };
            if let Some(value) = super::present(column.value_at(row)) {
                entries.push((name.to_string(), value));
            }
        }
        Ok(Some(PropertyMap::from_entries(entries)))
    }
}
