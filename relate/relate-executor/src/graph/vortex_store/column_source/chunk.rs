//! The columnar scan's chunk constructor (ADR-1065 point 3): one batch of
//! node ids grown into one typed [`Column`] from the source's decoded row
//! groups, with the zone unioned from the same groups' file statistics. One
//! pass resolves every id to its `(part, group)` and row — ascending ids walk
//! a running group cursor with dense (`id - id_min`) offsets — and the gather
//! then reads the decoded typed buffers directly, never a typed -> `Value` ->
//! typed round trip. The values-only shape ([`ColumnSource::chunk_values`])
//! takes a contiguous run's cells from the same decoded typed group buffer
//! (one per touched group per key) and a scattered selection's cells from
//! each touched group's chunk, so a scattered read costs the ids it names,
//! never the groups' rows.

use std::cmp::Ordering;
use std::sync::Arc;

use relate_core::{NodeId, Result, Value};

use crate::exec::chunk::{Column, ColumnZone};

use super::super::ctx::ReadCtx;
use super::super::row_group::{GroupMeta, GroupZone};
use super::{group_in, part_table, ColumnSource, GroupColumn, Parts};

/// One decoded group column with the `(out_row, group_row)` positions the
/// batch places from it.
type Gathered = (Arc<Column>, Vec<(usize, usize)>);

impl ColumnSource {
    /// The columnar scan's chunk constructor (ADR-1065 point 3): one typed
    /// [`Column`] for a batch `ids` in order, gathered from the decoded group
    /// columns, with the zone unioned from the touched groups' file
    /// statistics instead of folded over the gathered buffer. `Ok(None)` when
    /// the source cannot answer the whole batch (an id it does not hold, or a
    /// part where `key` is residual), so the caller builds the column from the
    /// compact records; a decode failure is the typed error it is.
    pub(in crate::graph::vortex_store) fn chunk_column(
        &self,
        ids: &[NodeId],
        kid: u32,
        key: &str,
        read: &mut ReadCtx,
    ) -> Result<Option<Column>> {
        self.gather_column(ids, GroupColumn::Key(kid, key), read)
    }

    /// One promoted key's single cell at `row` (group-relative): the
    /// whole-node single-row read's cell, with no `rows`/output buffer and one
    /// leaf chunk decode per touched `(part, group, key)` — a repeated read of
    /// the chunk reuses its retained scalar probe. The block reader answers
    /// the group's serialized chunk; a chunk it does not hold (a dictionary's
    /// separate leaves) falls back to the decoded group column. `Ok(None)`
    /// when the part does not carry the column.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::graph::vortex_store) fn key_cell(
        &self,
        parts: &Parts,
        part: usize,
        group: usize,
        kid: u32,
        key: &str,
        row: usize,
        read: &mut ReadCtx,
    ) -> Result<Option<Option<Value>>> {
        let table = part_table(&parts.tables, part)?;
        let Some(index) = table.column_index(key) else {
            return Ok(None);
        };
        let Some(array) = self.block_array(parts, index, part, group)? else {
            let Some(column) = self.key_column_in(parts, part, kid, key, group, read)? else {
                return Ok(None);
            };
            return Ok(Some(super::present(column.value_at(row))));
        };
        // The leaf the block reader answered is the one that places the group
        // inside its chunk, exactly as the encoded-array read takes it.
        let base = table.leaf_offset(index, group).unwrap_or(0);
        self.decoded_cells
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let cell = table
            .probed_cells(&array, kid, &[base + row], read.of(table.session()))?
            .into_iter()
            .next()
            .expect("the requested row answers one cell");
        Ok(Some(cell))
    }

    /// One promoted key's cells for `ids` in order — the values-only batch
    /// read (`PropStore::slice`, the aggregate, projection, `ORDER BY`,
    /// grouping-key and row-fill shape). A contiguous run per touched group
    /// takes the group's decoded typed buffer once ([`Self::group_cells`]);
    /// a scattered selection reads each touched group's chunk once and
    /// decodes only its requested cells, so it is bounded by the ids it
    /// names. `Ok(None)` when the source cannot answer the whole batch (an
    /// id it does not hold, or a part where `key` is residual), so the
    /// caller falls back exactly as the typed gather's decline does.
    pub(in crate::graph::vortex_store) fn chunk_values(
        &self,
        ids: &[NodeId],
        kid: u32,
        key: &str,
        read: &mut ReadCtx,
    ) -> Result<Option<Column>> {
        let parts = self.snapshot();
        let located = self.locate(&parts, ids, read)?;
        if located.iter().any(Option::is_none) {
            return Ok(None);
        }
        let mut values: Vec<Value> = vec![Value::Null; ids.len()];
        for ((part, group), mut members) in super::bucket_rows(&located, 0..ids.len()) {
            // The group's cells read in ascending row order, then scattered
            // back to each id's position — the batch's order is the caller's.
            members.sort_unstable_by_key(|&(_, row)| row);
            let rows: Vec<usize> = members.iter().map(|&(_, row)| row).collect();
            let Some(cells) =
                self.group_cells(&parts, part, group, GroupColumn::Key(kid, key), &rows, read)?
            else {
                return Ok(None);
            };
            for (&(index, _), cell) in members.iter().zip(cells) {
                if let Some(cell) = cell {
                    values[index] = cell;
                }
            }
        }
        Ok(Some(Column::from_values(&values)))
    }

    /// The node label-list column for `ids`, gathered from the decoded group
    /// label lists (the batch projection's `labels(n)` read). `Ok(None)` when
    /// a part seals no label column or an id is outside every part.
    pub(in crate::graph::vortex_store) fn chunk_labels(
        &self,
        ids: &[NodeId],
        read: &mut ReadCtx,
    ) -> Result<Option<Column>> {
        self.gather_column(ids, GroupColumn::Labels, read)
    }

    /// One typed [`Column`] for `ids` in order, gathered from `column`'s
    /// decoded group columns. A key's zone is unioned from the touched
    /// groups' file statistics; a label list carries no statistics, so its
    /// zone is the empty no-estimate one.
    fn gather_column(
        &self,
        ids: &[NodeId],
        column: GroupColumn<'_>,
        read: &mut ReadCtx,
    ) -> Result<Option<Column>> {
        let parts = self.snapshot();
        let located = self.locate(&parts, ids, read)?;
        // The whole batch must be located; a group's members bucket together so
        // the group column is decoded once and every member gathers from it.
        if located.iter().any(Option::is_none) {
            return Ok(None);
        }
        let buckets = super::bucket_rows(&located, 0..ids.len());
        let mut gathered: Vec<Gathered> = Vec::with_capacity(buckets.len());
        let mut zones: Vec<GroupZone> = Vec::with_capacity(buckets.len());
        for ((part, group), positions) in buckets {
            let Some(decoded) = self.column_in(&parts, part, group, column, read)? else {
                return Ok(None);
            };
            if let GroupColumn::Key(kid, key) = column {
                if let Some(zone) = self.zone_in(&parts, part, kid, key, group, read)? {
                    zones.push(zone);
                }
            }
            gathered.push((decoded, positions));
        }
        let sources: Vec<(&Column, &[(usize, usize)])> = gathered
            .iter()
            .map(|(column, positions)| (column.as_ref(), positions.as_slice()))
            .collect();
        Ok(Some(Column::gather_parts(
            ids.len(),
            &sources,
            union_zones(&zones),
        )))
    }

    /// Resolve each id to its `(part, group, row)`, or `None` when no part
    /// holds it. Ascending ids walk a running group cursor: a part's groups are
    /// ascending, so the cursor only advances, and a dense group's row is the
    /// `id - id_min` offset with no id-list binary search. Any other order
    /// resolves each id by its group range.
    pub(in crate::graph::vortex_store) fn locate(
        &self,
        parts: &Parts,
        ids: &[NodeId],
        read: &mut ReadCtx,
    ) -> Result<Vec<Option<(usize, usize, usize)>>> {
        let mut out: Vec<Option<(usize, usize, usize)>> = Vec::with_capacity(ids.len());
        if parts_ascending(parts) && ids.windows(2).all(|pair| pair[0] <= pair[1]) {
            let (mut part, mut group) = (0usize, 0usize);
            for &id in ids {
                let mut resolved = None;
                loop {
                    if part >= parts.tables.len() {
                        break;
                    }
                    let table = match parts.tables[part].as_deref() {
                        Some(table) => table,
                        None => {
                            part += 1;
                            group = 0;
                            continue;
                        }
                    };
                    let groups = table.groups();
                    let Some(meta) = groups.get(group).copied() else {
                        part += 1;
                        group = 0;
                        continue;
                    };
                    if id > meta.id_max {
                        group += 1;
                        continue;
                    }
                    if id >= meta.id_min {
                        resolved = self
                            .row_in(parts, part, group, &meta, id, read)?
                            .map(|row| (part, group, row));
                    }
                    break;
                }
                out.push(resolved);
            }
            return Ok(out);
        }
        for &id in ids {
            out.push(match group_in(&parts.tables, id) {
                Some((part, group)) => {
                    let meta = part_table(&parts.tables, part)?
                        .groups()
                        .get(group)
                        .copied()
                        .ok_or_else(|| {
                            relate_core::Error::storage(format!(
                                "row group {group} is out of range"
                            ))
                        })?;
                    self.row_in(parts, part, group, &meta, id, read)?
                        .map(|row| (part, group, row))
                }
                None => None,
            });
        }
        Ok(out)
    }

    /// One id's row inside `(part, group)`: the `id - id_min` offset on a dense
    /// group, a binary search of the group's cached id list on a gapped one.
    pub(super) fn row_in(
        &self,
        parts: &Parts,
        part: usize,
        group: usize,
        meta: &GroupMeta,
        id: NodeId,
        read: &mut ReadCtx,
    ) -> Result<Option<usize>> {
        if meta.dense() {
            return Ok(Some((id - meta.id_min) as usize));
        }
        Ok(self
            .group_id_list(parts, part, group, read)?
            .binary_search(&id)
            .ok())
    }

    /// One id's `key` cell, read from its group's typed cache or the cold block
    /// reader — the lean single-id read behind `PropStore::point`, with no
    /// per-call `Vec`/bucket allocation. A scan's ids ascend, so the second
    /// read in one dense group decodes that group's typed column once and
    /// every later read of the group indexes it directly (the running group
    /// cursor); a scattered read never warms the cursor and keeps the leaf
    /// read. `Ok(None)` when no part holds the id; `Ok(Some(cell))` otherwise,
    /// `cell` absent for a null slot.
    pub(in crate::graph::vortex_store) fn point(
        &self,
        ts: u64,
        id: NodeId,
        kid: u32,
        name: &str,
        read: &mut ReadCtx,
    ) -> Result<Option<Option<Value>>> {
        if ts < self.base_ts {
            return Ok(None);
        }
        let parts = self.snapshot();
        let Some((part, group)) = group_in(&parts.tables, id) else {
            return Ok(None);
        };
        let meta = part_table(&parts.tables, part)?
            .groups()
            .get(group)
            .copied()
            .ok_or_else(|| {
                relate_core::Error::storage(format!("row group {group} is out of range"))
            })?;
        if let Some(cell) = with_cursor(self, |cursor| {
            cursor
                .hit(kid, part, group, id)
                .map(|(column, row)| super::present(column.value_at(row)))
        }) {
            self.cursor_cells
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            #[cfg(feature = "test-hooks")]
            super::super::note_cursor_hit();
            return Ok(Some(cell));
        }
        let Some(row) = self.row_in(&parts, part, group, &meta, id, read)? else {
            return Ok(None);
        };
        // The second hit in one dense group: decode the group's typed column
        // once and answer this read and every later one of the group from it.
        let same_group = with_cursor(self, |cursor| cursor.last == Some((kid, part, group)));
        if same_group && meta.dense() {
            if let Some(column) =
                self.column_in(&parts, part, group, GroupColumn::Key(kid, name), read)?
            {
                let cell = super::present(column.value_at(row));
                with_cursor(self, move |cursor| {
                    cursor.place(kid, part, group, &meta, column)
                });
                return Ok(Some(cell));
            }
        }
        with_cursor(self, |cursor| cursor.leave(kid, part, group));
        // A cold single cell indexes the group's decoded typed buffer — one
        // bulk decode per touched `(part, group, kid)`, never a per-cell
        // `execute_scalar` probe (the typed direct cell read).
        self.decoded_cells
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        match self.key_column_in(&parts, part, kid, name, group, read)? {
            Some(column) => Ok(Some(super::present(column.value_at(row)))),
            None => Ok(None),
        }
    }
}

thread_local! {
    /// The ascending point cursor per `(source, thread)`: a scan's point reads
    /// run on one thread, so the last group it resolved and that group's live
    /// typed column need no cross-thread lock.
    static CURSORS: std::cell::RefCell<
        std::collections::HashMap<usize, PointCursor>,
    > = std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Run `f` over `source`'s per-thread point cursor.
fn with_cursor<R>(source: &ColumnSource, f: impl FnOnce(&mut PointCursor) -> R) -> R {
    let key = source as *const ColumnSource as usize;
    CURSORS.with(|cursors| f(cursors.borrow_mut().entry(key).or_default()))
}

/// The ascending point cursor (ADR-1065 point 3): the last `(kid, part,
/// group)` a point read resolved and, once a second read landed in the same
/// dense group, that group's decoded typed column. One lock, one range check
/// and one typed index answer a scan's ascending point reads; a scattered read
/// keeps the leaf read and never decodes a whole group for one cell.
#[derive(Default)]
pub(super) struct PointCursor {
    /// The last resolved group, whichever way it was answered.
    pub(super) last: Option<(u32, usize, usize)>,
    /// The live dense-group column, when the last group was read twice.
    live: Option<LiveGroup>,
}

/// One dense group's decoded column and the id range it indexes.
struct LiveGroup {
    kid: u32,
    part: usize,
    group: usize,
    id_min: i64,
    rows: usize,
    column: Arc<Column>,
}

impl PointCursor {
    /// The live column and `id`'s row inside it, when the column holds
    /// `(kid, part, group)` and `id` lies inside its dense range.
    fn hit(
        &self,
        kid: u32,
        part: usize,
        group: usize,
        id: NodeId,
    ) -> Option<(&Arc<Column>, usize)> {
        let live = self.live.as_ref()?;
        let row = usize::try_from(id - live.id_min)
            .ok()
            .filter(|row| *row < live.rows)?;
        (live.kid == kid && live.part == part && live.group == group).then_some((&live.column, row))
    }

    /// Install `column` as the live group.
    fn place(
        &mut self,
        kid: u32,
        part: usize,
        group: usize,
        meta: &GroupMeta,
        column: Arc<Column>,
    ) {
        self.last = Some((kid, part, group));
        self.live = Some(LiveGroup {
            kid,
            part,
            group,
            id_min: meta.id_min,
            rows: meta.rows,
            column,
        });
    }

    /// Record a group answered without the cursor, retiring a stale live one.
    fn leave(&mut self, kid: u32, part: usize, group: usize) {
        self.last = Some((kid, part, group));
        if self
            .live
            .as_ref()
            .is_some_and(|live| (live.kid, live.part, live.group) != (kid, part, group))
        {
            self.live = None;
        }
    }
}

/// Whether the parts' non-empty id ranges ascend strictly — the running cursor's
/// one precondition. A sharded checkpoint stages its parts in id order, so this
/// holds; an out-of-order set falls back to the per-id group lookup.
fn parts_ascending(parts: &Parts) -> bool {
    let mut previous_max: Option<i64> = None;
    for table in parts.tables.iter().flatten() {
        for meta in table.groups() {
            if let Some(last) = previous_max {
                if meta.id_min <= last {
                    return false;
                }
            }
            previous_max = Some(meta.id_max);
        }
    }
    true
}

/// The zone the touched groups describe, from their own statistics: the null
/// counts summed and the non-null bounds unioned. Bounds that do not order
/// against each other (a key of two kinds across parts) void to none, the
/// same no-estimate rule the fold keeps.
fn union_zones(zones: &[GroupZone]) -> ColumnZone {
    let mut null_count = 0u64;
    let mut min: Option<Value> = None;
    let mut max: Option<Value> = None;
    let mut ordered = true;
    for zone in zones {
        null_count = null_count.saturating_add(zone.null_count);
        if let (Some(low), Some(high)) = (zone.min.clone(), zone.max.clone()) {
            min = Some(match min {
                None => low,
                Some(current) => match current.compare(&low) {
                    Some(Ordering::Greater) => low,
                    Some(_) => current,
                    None => {
                        ordered = false;
                        current
                    }
                },
            });
            max = Some(match max {
                None => high,
                Some(current) => match current.compare(&high) {
                    Some(Ordering::Less) => high,
                    Some(_) => current,
                    None => {
                        ordered = false;
                        current
                    }
                },
            });
        }
    }
    if ordered {
        ColumnZone::from_stats(null_count, min, max)
    } else {
        ColumnZone::from_stats(null_count, None, None)
    }
}
