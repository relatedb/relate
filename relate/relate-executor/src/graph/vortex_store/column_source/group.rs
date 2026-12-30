//! The group-level decode of the row-group store (ADR-1065): one row
//! group's zone vector, its decoded typed column (the bounded cache or the
//! block reader), its node-id list and its requested cells — the reads the
//! batched paths gather from. Split from the parent module to keep it under
//! the file-size gate; the source's snapshot, charge and counters stay there.

use std::sync::atomic::Ordering as AtomicOrdering;
use std::sync::Arc;

use relate_core::{Error, Result, Value};
use vortex::array::ArrayRef;

use crate::exec::chunk::Column;

use super::super::ctx::ReadCtx;
use super::super::row_group::GroupZone;
use super::super::vortex_error;
use super::caches::{column_bytes, zone_bytes, CacheKey, LabelKey, LeafKey, ZoneKey};
use super::column;
use super::{contiguous, part_table, present, ColumnSource, GroupColumn, Parts};

impl ColumnSource {
    /// One group's zone (min, max, null count) for `key`, read from the
    /// file's statistics — no column data is decoded. `None` when the part
    /// does not carry the key.
    #[cfg(test)]
    pub(in crate::graph::vortex_store) fn zone(
        &self,
        part: usize,
        kid: u32,
        key: &str,
        group: usize,
    ) -> Result<Option<GroupZone>> {
        let parts = self.snapshot();
        self.zone_in(&parts, part, kid, key, group, &mut ReadCtx::new())
    }

    /// [`Self::zone`] over one snapshot: the batched paths hold one snapshot
    /// across their zone lookups so the tables and their caches stay one base.
    /// A cache miss decodes the zone table through the read's context.
    pub(in crate::graph::vortex_store) fn zone_in(
        &self,
        parts: &Parts,
        part: usize,
        kid: u32,
        key: &str,
        group: usize,
        read: &mut ReadCtx,
    ) -> Result<Option<GroupZone>> {
        let table = part_table(&parts.tables, part)?;
        if table.column_kind(key).is_none() {
            return Ok(None);
        }
        Ok(self
            .zone_vector(parts, part, kid, key, read)?
            .get(group)
            .cloned())
    }

    /// One row group's row count — the denominator of a zone's non-null
    /// presence fact.
    pub(in crate::graph::vortex_store) fn group_rows(
        &self,
        parts: &Parts,
        part: usize,
        group: usize,
    ) -> Result<usize> {
        part_table(&parts.tables, part)?
            .groups()
            .get(group)
            .map(|meta| meta.rows)
            .ok_or_else(|| Error::storage(format!("row group {group} is out of range")))
    }

    /// The part's whole zone vector for `key`, decoded from the file's
    /// statistics once and cached under the key's interned id: every group's
    /// zone lookup reads this vector instead of re-decoding the zone table.
    fn zone_vector(
        &self,
        parts: &Parts,
        part: usize,
        kid: u32,
        key: &str,
        read: &mut ReadCtx,
    ) -> Result<Arc<Vec<GroupZone>>> {
        let cache_key: ZoneKey = (part, kid);
        self.note_cache_lock();
        if let Some(hit) = parts.zones.lock().unwrap().get(&cache_key) {
            return Ok(hit);
        }
        let table = part_table(&parts.tables, part)?;
        let zones = Arc::new(table.group_stats(key, read.of(table.session()))?);
        self.note_zone_decode();
        let size = zone_bytes(&zones);
        self.note_cache_lock();
        let mut cache = parts.zones.lock().unwrap();
        let before = cache.bytes;
        cache.insert(cache_key, Arc::clone(&zones), size, &parts.budget);
        let after = cache.bytes;
        drop(cache);
        parts.note_retained(after as i64 - before as i64);
        Ok(zones)
    }

    /// One group's ascending node ids, decoded once per `(part, group)` and
    /// cached for the batched read's per-id binary search and the point
    /// read's fallback over a gapped group.
    pub(in crate::graph::vortex_store) fn group_id_list(
        &self,
        parts: &Parts,
        part: usize,
        group: usize,
        read: &mut ReadCtx,
    ) -> Result<Arc<Vec<i64>>> {
        let cache_key = (part, group);
        self.note_cache_lock();
        if let Some(hit) = parts.group_ids.lock().unwrap().get(&cache_key) {
            return Ok(hit);
        }
        let table = part_table(&parts.tables, part)?;
        let ids = Arc::new(table.group_ids(group, read.of(table.session()))?);
        let size = (ids.len() as u64).saturating_mul(std::mem::size_of::<i64>() as u64);
        self.note_cache_lock();
        let mut cache = parts.group_ids.lock().unwrap();
        let before = cache.bytes;
        cache.insert(cache_key, Arc::clone(&ids), size, &parts.budget);
        let after = cache.bytes;
        drop(cache);
        parts.note_retained(after as i64 - before as i64);
        Ok(ids)
    }

    /// One group's decoded typed column for `key`, zone seeded from the
    /// file's statistics, served from the bounded cache when a prior read
    /// decoded the same `(part, key, group)`. `None` when the part does not
    /// carry the key.
    #[cfg(test)]
    pub(in crate::graph::vortex_store) fn column(
        &self,
        part: usize,
        kid: u32,
        key: &str,
        group: usize,
    ) -> Result<Option<Arc<Column>>> {
        let parts = self.snapshot();
        self.column_in(
            &parts,
            part,
            group,
            GroupColumn::Key(kid, key),
            &mut ReadCtx::new(),
        )
    }

    /// [`Self::column`] over one snapshot: the decode and the cache insert
    /// read and write the same snapshot, so the table and its caches stay one
    /// base.
    pub(in crate::graph::vortex_store) fn column_in(
        &self,
        parts: &Parts,
        part: usize,
        group: usize,
        column: GroupColumn<'_>,
        read: &mut ReadCtx,
    ) -> Result<Option<Arc<Column>>> {
        match column {
            GroupColumn::Key(kid, key) => self.key_column_in(parts, part, kid, key, group, read),
            GroupColumn::Labels => self.labels_column_in(parts, part, group, read),
        }
    }

    /// One promoted key's decoded group column, from the group's decoded array
    /// (the block reader when the chunk is one serialized array, else a
    /// single-column scan of the group's rows) through one bulk typed decode —
    /// never an `execute_scalar` + `Value` per row, and never a per-call scan
    /// setup when the block reader answers.
    pub(in crate::graph::vortex_store) fn key_column_in(
        &self,
        parts: &Parts,
        part: usize,
        kid: u32,
        key: &str,
        group: usize,
        read: &mut ReadCtx,
    ) -> Result<Option<Arc<Column>>> {
        let table = part_table(&parts.tables, part)?;
        let Some(kind) = table.column_kind(key) else {
            return Ok(None);
        };
        let cache_key: CacheKey = (part, group, kid);
        self.note_cache_lock();
        if let Some(hit) = parts.cache.lock().unwrap().get(&cache_key) {
            return Ok(Some(hit));
        }
        let index = table
            .column_index(key)
            .expect("the part carries the key it reports a kind for");
        let rows = table.groups().get(group).map_or(0, |meta| meta.rows);
        // The chunk's serialized array decoded once, its group's rows sliced
        // out — no Vortex scan per column. The decode is transient: the typed
        // column cached below is the one representation of this group, so the
        // block reader is never retained beside it. A chunk that is not one
        // serialized array (a dictionary's separate leaves) falls to the
        // group's single-column scan.
        let (array, first) = match table.leaf_array(index, group)? {
            Some(array) => {
                self.chunk_decodes.fetch_add(1, AtomicOrdering::Relaxed);
                (array, table.leaf_offset(index, group).unwrap_or(0))
            }
            None => (table.group_field(key, group)?, 0),
        };
        self.decoded_groups.fetch_add(1, AtomicOrdering::Relaxed);
        // A column with no zone table (a constant column the writer wholly
        // encoded) folds its zone over the decoded buffer; every other column
        // is seeded from its statistics.
        let zone = self.zone_in(parts, part, kid, key, group, read)?;
        let column = Arc::new(column::build_column(
            kind,
            &array,
            first,
            rows,
            zone.as_ref(),
            read.of(table.session()),
        )?);
        self.note_typed_buffer();
        let size = column_bytes(&column);
        self.note_cache_lock();
        let mut cache = parts.cache.lock().unwrap();
        let before = cache.bytes;
        cache.insert(cache_key, Arc::clone(&column), size, &parts.budget);
        let after = cache.bytes;
        let retained = cache.contains(&cache_key);
        drop(cache);
        parts.note_retained(after as i64 - before as i64);
        // One representation per `(part, group, kid)`: a retained typed column
        // replaces the group's block reader.
        if retained {
            self.note_cache_lock();
            let freed = parts
                .leaves
                .lock()
                .unwrap()
                .remove(&(part, index, group), &parts.budget);
            if freed != 0 {
                parts.note_retained(-(freed as i64));
            }
        }
        Ok(Some(column))
    }

    /// One group's requested cells of `column`, in `rows` order
    /// (group-relative, ascending). A contiguous run — a scan chunk inside
    /// one group, a whole group, an `id(n)` range — reads the group's
    /// decoded typed column once ([`Self::column_in`], the typed buffer per
    /// touched group); a scattered selection reads the group's chunk array
    /// through the block reader (the shared leaf cache) and only the named
    /// rows' scalars, so it stays bounded by the ids it names. A chunk the
    /// block reader does not answer (a dictionary's separate leaves) falls
    /// back to the decoded group column, so the answer never depends on the
    /// encoding. `Ok(None)` when the part does not carry the column.
    pub(in crate::graph::vortex_store) fn group_cells(
        &self,
        parts: &Parts,
        part: usize,
        group: usize,
        column: GroupColumn<'_>,
        rows: &[usize],
        read: &mut ReadCtx,
    ) -> Result<Option<Vec<Option<Value>>>> {
        // A contiguous run reads the group's decoded typed column once (the
        // typed buffer per touched group) and takes its cells from that
        // buffer, instead of materializing each cell from the chunk; a
        // scattered selection keeps the per-cell read, bounded by the rows
        // it names.
        if contiguous(rows.iter().copied()) {
            if let Some(column) = self.column_in(parts, part, group, column, read)? {
                return Ok(Some(
                    rows.iter()
                        .map(|&row| present(column.value_at(row)))
                        .collect(),
                ));
            }
        }
        match column {
            GroupColumn::Key(kid, key) => self.key_cells(parts, part, kid, key, group, rows, read),
            // The label list is a part-wide row-built column, not a promoted
            // chunk: its decoded group column answers, indexed per cell.
            GroupColumn::Labels => {
                let Some(column) = self.labels_column_in(parts, part, group, read)? else {
                    return Ok(None);
                };
                Ok(Some(
                    rows.iter()
                        .map(|&row| present(column.value_at(row)))
                        .collect(),
                ))
            }
        }
    }

    /// [`Self::group_cells`] for one promoted key: the group's serialized
    /// chunk array decoded once (cached), then the requested rows' scalars.
    #[allow(clippy::too_many_arguments)]
    fn key_cells(
        &self,
        parts: &Parts,
        part: usize,
        kid: u32,
        key: &str,
        group: usize,
        rows: &[usize],
        read: &mut ReadCtx,
    ) -> Result<Option<Vec<Option<Value>>>> {
        // One row is the whole-node point read's shape: the single-cell body
        // answers it without the rows/absolute/output buffers.
        if let [row] = rows {
            return Ok(self
                .key_cell(parts, part, group, kid, key, *row, read)?
                .map(|cell| vec![cell]));
        }
        let table = part_table(&parts.tables, part)?;
        let Some(index) = table.column_index(key) else {
            return Ok(None);
        };
        let Some(array) = self.block_array(parts, index, part, group)? else {
            // A chunk that is not one serialized array: the decoded group
            // column answers, still read at the requested cells alone.
            let Some(column) = self.key_column_in(parts, part, kid, key, group, read)? else {
                return Ok(None);
            };
            return Ok(Some(
                rows.iter()
                    .map(|&row| present(column.value_at(row)))
                    .collect(),
            ));
        };
        // The leaf the block reader answered is the one that places the group
        // inside its chunk, exactly as the encoded-array read takes it.
        let base = table.leaf_offset(index, group).unwrap_or(0);
        let absolute: Vec<usize> = rows.iter().map(|&row| base + row).collect();
        let cells = table.probed_cells(&array, kid, &absolute, read.of(table.session()))?;
        self.decoded_cells
            .fetch_add(cells.len() as u64, AtomicOrdering::Relaxed);
        Ok(Some(cells))
    }

    /// One promoted key's **encoded** group array: the block reader's chunk
    /// array sliced to the group's rows, or the group's single-column scan
    /// when the chunk is not one serialized array — the array the pushed
    /// predicate's compare kernels run on, never the typed [`Column`] decode.
    /// `None` when the part does not carry the key.
    pub(in crate::graph::vortex_store) fn array_in(
        &self,
        parts: &Parts,
        part: usize,
        key: &str,
        group: usize,
    ) -> Result<Option<ArrayRef>> {
        let table = part_table(&parts.tables, part)?;
        if table.column_kind(key).is_none() {
            return Ok(None);
        }
        let index = table
            .column_index(key)
            .expect("the part carries the key it reports a kind for");
        let rows = table.groups().get(group).map_or(0, |meta| meta.rows);
        match self.block_array(parts, index, part, group)? {
            Some(array) => {
                let first = table.leaf_offset(index, group).unwrap_or(0);
                let array = array.slice(first..first + rows).map_err(vortex_error)?;
                Ok(Some(array))
            }
            None => Ok(Some(table.group_field(key, group)?)),
        }
    }

    /// The group's decoded array from the block reader, decoding and caching
    /// the chunk's serialized array on first use — `None` when the chunk is
    /// not one serialized array (the scan fallback answers).
    pub(in crate::graph::vortex_store) fn block_array(
        &self,
        parts: &Parts,
        index: usize,
        part: usize,
        group: usize,
    ) -> Result<Option<vortex::array::ArrayRef>> {
        let cache_key: LeafKey = (part, index, group);
        self.note_cache_lock();
        if let Some(hit) = parts.leaves.lock().unwrap().get(&cache_key) {
            self.leaf_hits.fetch_add(1, AtomicOrdering::Relaxed);
            return Ok(Some((*hit).clone()));
        }
        self.leaf_misses.fetch_add(1, AtomicOrdering::Relaxed);
        let Some(array) = part_table(&parts.tables, part)?.leaf_array(index, group)? else {
            return Ok(None);
        };
        self.chunk_decodes.fetch_add(1, AtomicOrdering::Relaxed);
        self.cache_leaf(parts, cache_key, array.clone());
        Ok(Some(array))
    }

    /// One group's decoded label-list column: each row's labels as a
    /// `Value::List` of strings, an absent list as the empty list (the
    /// compact record's own shape). `None` when the part seals no label
    /// column.
    fn labels_column_in(
        &self,
        parts: &Parts,
        part: usize,
        group: usize,
        read: &mut ReadCtx,
    ) -> Result<Option<Arc<Column>>> {
        let table = part_table(&parts.tables, part)?;
        let Some(label_column) = table.label_column() else {
            return Ok(None);
        };
        let cache_key: LabelKey = (part, group);
        self.note_cache_lock();
        if let Some(hit) = parts.labels.lock().unwrap().get(&cache_key) {
            return Ok(Some(hit));
        }
        let values = table.read_group(label_column, group, read.of(table.session()))?;
        self.decoded_groups.fetch_add(1, AtomicOrdering::Relaxed);
        let cells: Vec<Value> = values
            .into_iter()
            .map(|cell| cell.unwrap_or_else(|| Value::List(Vec::new().into())))
            .collect();
        let column = Arc::new(Column::from_values(&cells));
        self.note_typed_buffer();
        let size = column_bytes(&column);
        self.note_cache_lock();
        let mut cache = parts.labels.lock().unwrap();
        let before = cache.bytes;
        cache.insert(cache_key, Arc::clone(&column), size, &parts.budget);
        let after = cache.bytes;
        drop(cache);
        parts.note_retained(after as i64 - before as i64);
        Ok(Some(column))
    }
}
