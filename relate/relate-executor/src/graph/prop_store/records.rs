//! The compact records' side of the property-store seam: packed-record
//! reads (ADR-0909), the batch views that decode each record once, and the
//! [`PropStore`] implementation the default engine runs on.

use relate_core::{NodeId, Result, Value};
use relate_names::PropKeyId;

use crate::store::{gather, Fixed, Gathered, PropsView, Slot, StrBlock, STR_BLOCK};

use super::*;

/// The live record of node `id` visible at `ts`: the one resolution every
/// record read below starts from.
#[inline]
pub(super) fn live_at<'g>(
    nodes: &'g id_vec::IdReadGuard<'_, Chain<LiveNode>>,
    id: NodeId,
    ts: u64,
) -> Option<&'g LiveNode> {
    nodes
        .get(&id)
        .and_then(|vers| visible_version(vers, ts))
        .map(|v| v.live)
}

/// Whether the compact records, not the attached store, serve `kid`: the
/// one decline check of the record-only reads.
fn record_serves(store: Option<&dyn PropStore>, kid: PropKeyId) -> bool {
    !store.is_some_and(|s| s.carries(kid))
}

/// The slot of `kid` on node `id` visible at `ts`, [`Slot::ABSENT`] when
/// the node, version or key is missing. `hint` carries the key's position
/// from the previous record.
pub(crate) fn slot_of<'g>(
    nodes: &'g id_vec::IdReadGuard<'_, Chain<LiveNode>>,
    id: NodeId,
    ts: u64,
    kid: PropKeyId,
    hint: &mut usize,
) -> Slot<'g> {
    live_at(nodes, id, ts)
        .and_then(|live| live.props.view().slot_hinted(kid, hint))
        .unwrap_or(Slot::ABSENT)
}

/// One [`slot_of`] per row of `ids`, the key-position hint carried from
/// row to row; the single scan the gather and the visit both run.
fn slots_of<'g>(
    nodes: &'g id_vec::IdReadGuard<'_, Chain<LiveNode>>,
    ids: &'g [NodeId],
    ts: u64,
    kid: PropKeyId,
) -> impl ExactSizeIterator<Item = Slot<'g>> {
    let mut hint = 0;
    ids.iter()
        .map(move |&id| slot_of(nodes, id, ts, kid, &mut hint))
}

#[inline]
fn prop_row_of(
    nodes: &id_vec::IdReadGuard<'_, Chain<LiveNode>>,
    id: NodeId,
    ts: u64,
    kid: PropKeyId,
) -> Option<Value> {
    live_at(nodes, id, ts).and_then(|live| live.prop_by_id(kid))
}

/// [`prop_row_of`] with the key's record position carried from the
/// previous row in `hint`: records of one label mostly lay their keys out
/// alike, so a batch searches once and then confirms the position per row.
#[inline]
fn prop_row_hinted(
    nodes: &id_vec::IdReadGuard<'_, Chain<LiveNode>>,
    id: NodeId,
    ts: u64,
    kid: PropKeyId,
    hint: &mut usize,
) -> Option<Value> {
    live_at(nodes, id, ts).and_then(|live| live.props.view().get_owned_hinted(kid, hint))
}

/// Reusable storage for one batch's record views, held by the stage that
/// reads the batch and handed to [`BatchViews::open`]; empty between
/// batches, so a batch allocates nothing once the first has grown it.
#[derive(Default)]
pub(crate) struct ViewScratch(Vec<Option<PropsView<'static>>>);

impl ViewScratch {
    /// The views the scratch can hold without growing.
    #[cfg(test)]
    pub(crate) fn capacity(&self) -> usize {
        self.0.capacity()
    }
}

/// The record views of one batch of node ids, each decoded once (header
/// widths, count, section offsets) and read by any number of keys. A view
/// borrows the node read guard it was opened under and dies with the
/// batch, handing its storage back to the [`ViewScratch`]; nothing is
/// cached by node id across batches.
struct BatchViews<'g, 's> {
    views: Vec<Option<PropsView<'g>>>,
    home: &'s mut ViewScratch,
}

impl<'g, 's> BatchViews<'g, 's> {
    fn open(
        home: &'s mut ViewScratch,
        nodes: &'g id_vec::IdReadGuard<'_, Chain<LiveNode>>,
        ids: &[NodeId],
        ts: u64,
    ) -> Self {
        // `Vec` is covariant: the scratch's `'static` views narrow to `'g`.
        let mut views: Vec<Option<PropsView<'g>>> = std::mem::take(&mut home.0);
        views.extend(ids.iter().map(|id| {
            nodes
                .get(id)
                .and_then(|vers| visible_version(vers, ts))
                .map(|v| v.live.props.view())
        }));
        Self { views, home }
    }

    /// The value of `kid` on row `row`, its record position carried in `hint`.
    #[inline]
    fn get_owned(&self, row: usize, kid: PropKeyId, hint: &mut usize) -> Option<Value> {
        self.views[row].and_then(|view| view.get_owned_hinted(kid, hint))
    }
}

impl Drop for BatchViews<'_, '_> {
    fn drop(&mut self) {
        let mut views = std::mem::take(&mut self.views);
        views.clear();
        // The vector is empty, so the in-place collect keeps the allocation
        // and only the (erased) lifetime changes.
        self.home.0 = views.into_iter().map(|_| None).collect();
    }
}

/// The type-tagged column value at `row` of a store's typed column, in the
/// seam's `Option<Value>` shape.
fn column_cell(column: &Column, row: usize) -> Option<Value> {
    match column.value_at(row) {
        Value::Null => None,
        value => Some(value),
    }
}

impl Graph {
    /// The seam's one point-read resolution, stated once beside the trait it
    /// governs (ADR-0665 A/B): a store that carries `kid` answers — present or
    /// absent — and a key it does not carry (a residual the tier never held)
    /// falls to the compact records. A decode error is never a miss: it
    /// surfaces to the statement (ADR-0726's fallibility rule). Both read
    /// boundaries — the statement-resolved overlay and the whole-node batch —
    /// resolve through the same carry gate.
    pub(crate) fn point_through(
        &self,
        store: Option<&dyn PropStore>,
        ts: u64,
        id: NodeId,
        kid: PropKeyId,
    ) -> Result<Option<Value>> {
        match store {
            Some(store) if store.carries(kid) => store.point(ts, id, kid),
            _ => Ok(self.node_prop_row(id, ts, kid)),
        }
    }

    /// One key over a whole batch: the store's typed column or its batched
    /// row read when it carries `kid`, the compact records (under ONE read
    /// guard) otherwise.
    pub(crate) fn point_batch_through(
        &self,
        store: Option<&dyn PropStore>,
        ts: u64,
        ids: &[NodeId],
        kid: PropKeyId,
        out: &mut [Option<Value>],
    ) -> Result<()> {
        assert_eq!(
            ids.len(),
            out.len(),
            "ids and out lengths must match for point_batch_through"
        );
        if let Some(store) = store.filter(|store| store.carries(kid)) {
            self.store_batch_into(store, ts, ids, kid, out)?;
        } else {
            let nodes = self.nodes.read_guard();
            let mut hint = 0;
            for (i, &id) in ids.iter().enumerate() {
                out[i] = prop_row_hinted(&nodes, id, ts, kid, &mut hint);
            }
        }
        Ok(())
    }

    /// [`Self::point_batch_through`] for several keys of one batch: the
    /// records of `ids` that the compact records answer are opened as views
    /// once and read by every such key, so the record header is decoded
    /// once per node and not once per key. `kids[i]` is `None` for a key
    /// no record holds; `outs[i]` receives key `i`'s values.
    pub(crate) fn point_batches_through(
        &self,
        store: Option<&dyn PropStore>,
        ts: u64,
        ids: &[NodeId],
        kids: &[Option<PropKeyId>],
        outs: &mut [Vec<Option<Value>>],
        home: &mut ViewScratch,
    ) -> Result<()> {
        assert_eq!(kids.len(), outs.len(), "one out buffer per key");
        assert!(
            outs.iter().all(|out| out.len() == ids.len()),
            "every out buffer holds one slot per id"
        );
        let record_read =
            |kid: &Option<PropKeyId>| kid.is_some_and(|kid| record_serves(store, kid));
        if kids.iter().filter(|kid| record_read(kid)).count() < 2 {
            for (kid, out) in kids.iter().zip(outs.iter_mut()) {
                match kid {
                    Some(kid) => self.point_batch_through(store, ts, ids, *kid, out)?,
                    None => out.fill(None),
                }
            }
            return Ok(());
        }
        let nodes = self.nodes.read_guard();
        let views = BatchViews::open(home, &nodes, ids, ts);
        for (kid, out) in kids.iter().zip(outs.iter_mut()) {
            match kid {
                Some(kid) if record_serves(store, *kid) => {
                    let mut hint = 0;
                    for (row, slot) in out.iter_mut().enumerate() {
                        *slot = views.get_owned(row, *kid, &mut hint);
                    }
                }
                // The store carries this key: its answer is authoritative
                // (the compact records stripped it), so no record fallback.
                Some(kid) => match store {
                    Some(store) => self.store_batch_into(store, ts, ids, *kid, out)?,
                    None => out.fill(None),
                },
                None => out.fill(None),
            }
        }
        Ok(())
    }

    /// Fill `out` with one key's values from the store: its typed column for
    /// the batch when it answers one, its batched row read otherwise (the
    /// delta overlay's path). An unserved row is `None`.
    fn store_batch_into(
        &self,
        store: &dyn PropStore,
        ts: u64,
        ids: &[NodeId],
        kid: PropKeyId,
        out: &mut [Option<Value>],
    ) -> Result<()> {
        if let Some(column) = store.slice(ts, ids, kid)? {
            for (row, slot) in out.iter_mut().enumerate() {
                *slot = column_cell(&column, row);
            }
            return Ok(());
        }
        let rows = store.read_rows(ts, ids, std::slice::from_ref(&kid))?;
        for (slot, row) in out.iter_mut().zip(rows) {
            *slot = if row.served {
                row.values.into_iter().next().flatten()
            } else {
                None
            };
        }
        Ok(())
    }

    /// The values of `kid` on `ids` at `ts` as one typed column, read
    /// straight from the compact records. `None` when the attached store
    /// carries `kid` (its values are not in the records).
    pub(crate) fn gather_through<T: Fixed>(
        &self,
        store: Option<&dyn PropStore>,
        ts: u64,
        ids: &[NodeId],
        kid: PropKeyId,
    ) -> Option<Gathered<T>> {
        if !record_serves(store, kid) {
            return None;
        }
        let nodes = self.nodes.read_guard();
        Some(gather(slots_of(&nodes, ids, ts, kid)))
    }

    /// Call `visit(row, slot)` for every row of `ids` with the undecoded
    /// value of `kid` at `ts`, allocating nothing per row. `None` when the
    /// attached store carries `kid`.
    pub(crate) fn visit_slots_through(
        &self,
        store: Option<&dyn PropStore>,
        ts: u64,
        ids: &[NodeId],
        kid: PropKeyId,
        mut visit: impl FnMut(usize, Slot<'_>),
    ) -> Option<()> {
        if !record_serves(store, kid) {
            return None;
        }
        let nodes = self.nodes.read_guard();
        for (row, slot) in slots_of(&nodes, ids, ts, kid).enumerate() {
            visit(row, slot);
        }
        Some(())
    }

    /// True when every node active in `mask` carries a non-null value for
    /// `kid` at `ts`. One batched read of the active rows (the store's
    /// when it carries `kid`), never a point read per row.
    pub(crate) fn all_masked_prop_non_null_through(
        &self,
        store: Option<&dyn PropStore>,
        ts: u64,
        ids: &[NodeId],
        mask: &SelectionMask,
        kid: PropKeyId,
    ) -> Result<bool> {
        if mask.count_ones(ids.len()) == 0 {
            return Ok(true);
        }
        let active: Vec<NodeId> = mask.iter_set(ids.len()).map(|idx| ids[idx]).collect();
        let rows = match store {
            Some(store) if store.carries(kid) => {
                store.read_rows(ts, &active, std::slice::from_ref(&kid))?
            }
            _ => {
                let nodes = self.nodes.read_guard();
                active
                    .iter()
                    .map(|&id| RowRead {
                        served: true,
                        values: vec![prop_row_of(&nodes, id, ts, kid)],
                    })
                    .collect()
            }
        };
        Ok(rows.iter().all(|row| {
            row.served
                && row
                    .values
                    .first()
                    .and_then(Option::as_ref)
                    .is_some_and(|value| !value.is_null())
        }))
    }

    /// The compact records' slice-writing batch read: each id's `kid` cell
    /// written into `out` under one read guard, with no per-row `Vec` — the
    /// compact store's half of the batch read. The batch read calls this
    /// when no attached store carries the key.
    pub(crate) fn compact_prop_batch(
        &self,
        ts: u64,
        ids: &[NodeId],
        kid: PropKeyId,
        out: &mut [Option<Value>],
    ) {
        assert_eq!(
            ids.len(),
            out.len(),
            "ids and out lengths must match for compact_prop_batch"
        );
        let nodes = self.nodes.read_guard();
        for (slot, &id) in out.iter_mut().zip(ids) {
            *slot = prop_row_of(&nodes, id, ts, kid);
        }
    }

    /// The compact records' own point read — the default arm of
    /// [`PropStore::point`] and the per-statement resolution's fallback
    /// when the resolved store declines a key.
    pub(crate) fn node_prop_row(&self, id: NodeId, ts: u64, kid: PropKeyId) -> Option<Value> {
        let nodes = self.nodes.read_guard();
        prop_row_of(&nodes, id, ts, kid)
    }

    /// [`Value::eq_non_null`] of the value of `kid` on `id` at `ts` against
    /// `want`, read in place from the compact record: a missing node or key
    /// is `false`. `None` when the attached store carries `kid` (its values
    /// are not in the records), so the caller reads through the store.
    pub(crate) fn node_prop_eq_row(
        &self,
        store: Option<&dyn PropStore>,
        id: NodeId,
        ts: u64,
        kid: PropKeyId,
        want: &Value,
    ) -> Option<bool> {
        if !record_serves(store, kid) {
            return None;
        }
        let nodes = self.nodes.read_guard();
        let mut hint = 0;
        let slot = slot_of(&nodes, id, ts, kid, &mut hint);
        Some(!slot.is_null() && slot.value().eq_non_null(want))
    }

    /// The values of `kid` on `ids` at `ts` as string blocks of
    /// [`STR_BLOCK`] rows borrowed from the compact records: `read(base,
    /// block)` runs for each, `base` the index of the block's first row,
    /// while the read guard is held. `None` when the attached store carries
    /// `kid`.
    pub(crate) fn visit_str_blocks_through(
        &self,
        store: Option<&dyn PropStore>,
        ts: u64,
        ids: &[NodeId],
        kid: PropKeyId,
        mut read: impl FnMut(usize, &StrBlock<'_>),
    ) -> Option<()> {
        if !record_serves(store, kid) {
            return None;
        }
        let nodes = self.nodes.read_guard();
        let mut block = StrBlock::new();
        for (n, chunk) in ids.chunks(STR_BLOCK).enumerate() {
            block.fill(slots_of(&nodes, chunk, ts, kid));
            read(n * STR_BLOCK, &block);
        }
        Some(())
    }
}

/// The default store: the compact live records in the MVCC version chains.
impl PropStore for Graph {
    fn read_rows(&self, ts: u64, ids: &[NodeId], kids: &[PropKeyId]) -> Result<Vec<RowRead>> {
        let nodes = self.nodes.read_guard();
        Ok(ids
            .iter()
            .map(|&id| RowRead {
                served: true,
                values: kids
                    .iter()
                    .map(|&kid| prop_row_of(&nodes, id, ts, kid))
                    .collect(),
            })
            .collect())
    }

    // The compact records carry no columnar buffers: every batch-shaped
    // pushdown declines, and the caller runs its decoded path.
    fn columns(
        &self,
        _ts: u64,
        _ids: &[NodeId],
        _kids: &[PropKeyId],
    ) -> Result<Option<Vec<Column>>> {
        Ok(None)
    }

    fn slice(&self, _ts: u64, _ids: &[NodeId], _kid: PropKeyId) -> Result<Option<Column>> {
        Ok(None)
    }

    fn labels(&self, _ts: u64, _ids: &[NodeId]) -> Result<Option<Column>> {
        Ok(None)
    }

    fn filter(
        &self,
        _ts: u64,
        _ids: &[NodeId],
        _pred: &NodeBytecode,
        _consts: &[Value],
        _mask: &mut SelectionMask,
    ) -> Result<bool> {
        Ok(false)
    }

    fn fold(
        &self,
        _ts: u64,
        _ids: &[NodeId],
        _mask: &[u64],
        _pred: Option<(&NodeBytecode, &[Value])>,
        _key: GroupKeySource<'_>,
        _aggs: &[PushedAgg],
        _sink: &mut TableStorage,
    ) -> Result<bool> {
        Ok(false)
    }

    // The compact records carry every interned key and answer every
    // timestamp (visibility is resolved in `read_rows`).
    fn carries(&self, _kid: PropKeyId) -> bool {
        true
    }

    fn serves_at(&self, _ts: u64) -> bool {
        true
    }

    // The compact tier carries every key through `carries`; it has no
    // fixed column set to enumerate.
    fn keys(&self) -> Vec<PropKeyId> {
        Vec::new()
    }

    // The compact records ARE the live store: a publication changes them
    // directly, so there is nothing to feed a second representation.
    fn on_publication(&self, _ts: u64, _rows: &[PublishedRow]) {}

    // The compact records are the graph's own structure, charged by its
    // accounting; the tier adds nothing.
    fn retained_bytes(&self) -> u64 {
        0
    }

    fn take_pending_charge(&self) -> i64 {
        0
    }
}
