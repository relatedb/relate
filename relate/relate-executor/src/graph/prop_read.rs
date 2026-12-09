//! The engine-owned property-column seam (ADR-0734 point 3): the one read
//! boundary the point read, the scan chunk, the batch filter's zone check and
//! the aggregate fold go through. No Arrow or Vortex type is named here — a
//! backend plugs in by implementing [`PropertyColumns`] and attaching its
//! `Arc` where the restore attaches the Vortex source.
//!
//! **None is a miss; `Err` is a decode failure.** `Ok(None)` means the base
//! does not hold that (row, key) — a residual key, an id outside its parts,
//! or a row a commit changed since attach — and the compact record answers,
//! or, after the drop, the property is genuinely absent. It never stands for
//! a decode failure: `Err` is the typed storage error and travels to the
//! statement.
//!
//! The statement's promoted point-read memo lives on [`ExecGraph`], the
//! statement view (ADR-0734 point 3): it is charged to the graph's ADR-0042
//! counter and drained when the view drops.
//!
//! [`ExecGraph`]: crate::overlay::ExecGraph

use std::any::Any;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use relate_core::{NodeId, RelId, Result, Value};

// The seam's plain in-memory implementation (ADR-0734's extension point);
// the operator tests that run over it live beside the graph's test modules.
#[cfg(test)]
pub(crate) mod memory;

use crate::exec::chunk::{Column, ColumnZone};

use super::{visible_version, Graph};

/// The statement's promoted point-read memo's byte budget (ADR-0734's
/// point-read item): one statement's answer cache stops growing here, so a
/// read that touches a wide id range holds a bounded cache, never the store.
pub(crate) const POINT_MEMO_BUDGET: u64 = 1 << 16;

/// The statement's promoted point-read memo — the column source's
/// `Option<Value>` per `(id, key)`, so a repeated read in one statement is one
/// map lookup and one clone. Bounded by [`POINT_MEMO_BUDGET`] and charged to
/// the memory counter; the statement view drains it when it drops.
#[derive(Debug, Default)]
pub(crate) struct PointMemo {
    entries: HashMap<(NodeId, u32), (Option<Value>, u64)>,
    bytes: u64,
}

impl PointMemo {
    /// The memo's answer for one cell, when it has one.
    pub(crate) fn get(&self, id: NodeId, kid: u32) -> Option<Option<Value>> {
        self.entries.get(&(id, kid)).map(|(value, _)| value.clone())
    }

    /// Record one cell; returns the bytes it added (zero for an existing
    /// entry or a memo at [`POINT_MEMO_BUDGET`]).
    pub(crate) fn insert(&mut self, id: NodeId, kid: u32, value: Option<Value>) -> u64 {
        let slots =
            (std::mem::size_of::<(NodeId, u32)>() + std::mem::size_of::<Option<Value>>()) as u64;
        let bytes = slots.saturating_add(value.as_ref().map_or(0, Value::logical_bytes));
        if self.entries.contains_key(&(id, kid))
            || self.bytes.saturating_add(bytes) > POINT_MEMO_BUDGET
        {
            return 0;
        }
        self.entries.insert((id, kid), (value, bytes));
        self.bytes = self.bytes.saturating_add(bytes);
        bytes
    }

    /// Drain the memo's retained bytes — the statement view's release.
    pub(crate) fn take_bytes(&mut self) -> u64 {
        let bytes = self.bytes;
        self.entries.clear();
        self.bytes = 0;
        bytes
    }

    /// The memo's retained bytes.
    #[cfg(test)]
    pub(crate) fn bytes(&self) -> u64 {
        self.bytes
    }
}

/// The statement view's memo charge: a field guard whose drop releases the
/// memo's bytes from the graph's ADR-0042 counter — success, error and
/// cancellation alike. It holds its own handle on the memo, so the view
/// itself needs no `Drop` impl (which would extend every borrow to scope
/// end).
pub(crate) struct MemoCharge<'a> {
    base: &'a Graph,
    memo: Rc<RefCell<PointMemo>>,
}

impl<'a> MemoCharge<'a> {
    pub(crate) fn new(base: &'a Graph, memo: Rc<RefCell<PointMemo>>) -> Self {
        Self { base, memo }
    }
}

impl Drop for MemoCharge<'_> {
    fn drop(&mut self) {
        let bytes = self.memo.borrow_mut().take_bytes();
        self.base.charge(-(bytes as i64));
    }
}

/// One touched row group of a column source (ADR-0734 point 4): the group's
/// positions in the batch, one zone per requested key (in key order), and the
/// group's row count. `None` in `zones` means the part does not carry that
/// key — no fact, so the group is never skipped or folded on it.
pub(crate) struct ZoneGroup {
    pub(crate) indices: Vec<usize>,
    pub(crate) zones: Vec<Option<ColumnZone>>,
    /// The group's row count as the part records it — the count a zone fold
    /// answers with when the batch's indices cover the whole group.
    pub(crate) rows: usize,
}

/// One decoded row group (ADR-0734 point 8's builder view): the group's
/// ascending node ids, the part's promoted columns decoded for it alone, the
/// part's index, and which of its rows the tier still serves at the read's
/// snapshot. The source decodes and hands one group at a time, so a
/// whole-population reader holds one group's columns whatever the row-group
/// count.
pub(crate) struct ColumnGroup<'a> {
    part: usize,
    ids: &'a [i64],
    columns: &'a [(String, Column)],
    served: &'a [bool],
}

impl<'a> ColumnGroup<'a> {
    #[cfg_attr(not(feature = "vortex-store"), allow(dead_code))]
    pub(crate) fn new(
        part: usize,
        ids: &'a [i64],
        columns: &'a [(String, Column)],
        served: &'a [bool],
    ) -> Self {
        Self {
            part,
            ids,
            columns,
            served,
        }
    }

    /// The part this group belongs to — the per-part promotion scope.
    pub(crate) fn part(&self) -> usize {
        self.part
    }

    /// The group's ascending node ids.
    pub(crate) fn ids(&self) -> &'a [i64] {
        self.ids
    }

    /// The promoted key names this part carries, in the part's write order.
    pub(crate) fn keys(&self) -> impl Iterator<Item = &'a str> + '_ {
        self.columns.iter().map(|(name, _)| name.as_str())
    }

    /// Whether this part promotes `key`; a part that leaves the key residual
    /// answers it from the compact record, never from this group.
    pub(crate) fn carries(&self, key: &str) -> bool {
        self.columns.iter().any(|(name, _)| name == key)
    }

    /// Whether the tier still serves the row at the read's snapshot; a row a
    /// commit changed since attach answers from the compact or live tier.
    pub(crate) fn served(&self, row: usize) -> bool {
        self.served.get(row).copied().unwrap_or(false)
    }

    /// The row's value for `key`, `None` when the cell is null (an absent
    /// property) or the part does not carry the key.
    pub(crate) fn value(&self, row: usize, key: &str) -> Option<Value> {
        let (_, column) = self.columns.iter().find(|(name, _)| name == key)?;
        present(column.value_at(row))
    }

    /// Visit every promoted value the row carries, by the column's bare key.
    pub(crate) fn for_each(&self, row: usize, mut visit: impl FnMut(&str, &Value)) {
        for (name, column) in self.columns {
            let value = column.value_at(row);
            if !value.is_null() {
                visit(name, &value);
            }
        }
    }
}

/// A decoded cell as an absent-or-present property value: the column's null
/// slot is an absent property, never a read-through to a default.
pub(crate) fn present(value: Value) -> Option<Value> {
    if value.is_null() {
        None
    } else {
        Some(value)
    }
}

/// One row's committed promoted cells, as the seal decides them: the tier
/// either cannot fold the row yet (`Skip`), must drop it (`Delete`), or
/// writes these cells (in the part's key order).
#[cfg_attr(not(feature = "vortex-store"), allow(dead_code))]
pub(crate) enum SealRow {
    Skip,
    Delete,
    Cells(Vec<Option<Value>>),
}

/// One row's promoted cells: each key id beside its value (`None` for an
/// absent cell), in the row's part's column order.
pub(crate) type PromotedCells = Vec<(u32, Option<Value>)>;

/// The property-read contract the executor's read boundary dispatches to
/// (ADR-0734 point 3). A store that answers `point` for a key it does not
/// carry reports an absence the compact record cannot fill; every method
/// therefore answers honestly: `None` is a miss, `Err` is a decode failure.
pub(crate) trait PropertyColumns: Send + Sync + std::fmt::Debug + Any {
    /// One cell at snapshot `ts`: the value of `kid` on `id`.
    fn point(&self, ts: u64, id: NodeId, kid: u32) -> Result<Option<Value>>;

    /// Every promoted cell of one row as `(kid, value)` in the row's part's
    /// column order: one locate and one scan however many keys the part
    /// carries — the whole-node materialization's batch path. `None` when the
    /// tier does not hold the row.
    fn row_keys(&self, ts: u64, id: NodeId) -> Result<Option<PromotedCells>>;

    /// Scatter a batch into `out`; the returned positions are the ones the
    /// base does not answer, unsorted and duplicate ids included.
    fn point_batch(
        &self,
        ts: u64,
        ids: &[NodeId],
        kid: u32,
        out: &mut [Option<Value>],
    ) -> Result<Vec<usize>>;

    /// One typed column for the batch, its zone unioned from the backend's
    /// statistics; `Ok(None)` when it cannot answer the whole batch.
    fn column(&self, ts: u64, ids: &[NodeId], kid: u32) -> Result<Option<Column>>;

    /// Each touched group's batch positions and one zone per key, from
    /// statistics, no data decoded.
    fn zone_groups(&self, ts: u64, ids: &[NodeId], kids: &[u32]) -> Result<Option<Vec<ZoneGroup>>>;

    /// A builder's view: one decoded group at a time, at `ts`, carrying only
    /// the requested `kids` — a single-key builder decodes that key, never
    /// every promoted column.
    fn stream(
        &self,
        ts: u64,
        kids: &[u32],
        visit: &mut dyn FnMut(&ColumnGroup<'_>) -> Result<()>,
    ) -> Result<()>;

    /// Every promoted key the tier carries, as interned key ids.
    fn keys(&self) -> Vec<u32>;

    /// Whether the tier carries `kid` in any part.
    fn carries(&self, kid: u32) -> bool;

    /// Whether the tier answers reads at `ts`.
    #[cfg_attr(not(feature = "vortex-store"), allow(dead_code))]
    fn serves_at(&self, ts: u64) -> bool;

    /// The commit's changed ids (ADR-0734 point 6): fed inside the
    /// publication's write window, before the new timestamp becomes visible.
    fn on_publication(&self, ts: u64, ids: &[NodeId]);

    /// Fold the committed delta rows into the base at the checkpoint's cut
    /// `ts`. `decide` reads one row's committed cells (in the part's key
    /// order, once per row) under the graph's chain lock and answers whether
    /// the tier may fold it.
    #[cfg_attr(not(feature = "vortex-store"), allow(dead_code))]
    fn seal(
        &self,
        ts: u64,
        decide: &mut dyn FnMut(NodeId, &[u32]) -> Result<SealRow>,
    ) -> Result<()>;

    /// What the ADR-0042 counter charges: compressed chunks, decoded caches
    /// and the delta.
    fn retained_bytes(&self) -> u64;

    /// Take the retained-bytes change since the last drain, so a read's cache
    /// growth is charged exactly once (ADR-0734 point 9).
    fn take_pending_charge(&self) -> i64;
}

impl Graph {
    /// Install an engine-owned property-column tier — the tests' entry to a
    /// second implementation of the seam.
    #[cfg(test)]
    pub(crate) fn attach_columns(&self, columns: Arc<dyn PropertyColumns>) -> bool {
        self.columns.set(columns).is_ok()
    }

    /// The attached property-column tier, if any.
    pub(crate) fn columns(&self) -> Option<&Arc<dyn PropertyColumns>> {
        self.columns.get()
    }

    /// Whether a property-column tier is attached — the store-on flag every
    /// reader consults.
    #[doc(hidden)]
    pub fn has_column_source(&self) -> bool {
        self.columns.get().is_some()
    }

    /// The attached tier's retained bytes, or zero when none is attached —
    /// the term [`Graph::structure_bytes`] composes.
    pub(crate) fn column_source_structure_bytes(&self) -> u64 {
        self.columns
            .get()
            .map_or(0, |columns| columns.retained_bytes())
    }

    /// Run a tier operation and charge whatever retained structure it added
    /// or removed. Each mutation notes its exact delta on the tier, so
    /// concurrent callers drain disjoint sums and the charge never races the
    /// recount oracle.
    pub(crate) fn with_columns_charge<R>(
        &self,
        columns: &Arc<dyn PropertyColumns>,
        run: impl FnOnce() -> R,
    ) -> R {
        let result = run();
        self.charge(columns.take_pending_charge());
        result
    }

    /// The group-aware batched property read (ADR-0734 point 3). Answers
    /// `true` when a tier is attached and scattered `out`; the ids the tier
    /// cannot answer fall back to the compact records (`kid`'s). Answers
    /// `false` — the whole batch left to the caller's compact path — when no
    /// tier is attached.
    pub(crate) fn columnar_point_batch(
        &self,
        ids: &[NodeId],
        kid: Option<u32>,
        out: &mut [Option<Value>],
        ts: u64,
    ) -> Result<bool> {
        let Some(columns) = self.columns() else {
            return Ok(false);
        };
        let Some(kid) = kid else {
            // The key was never interned, so no node carries it; the tier
            // interns every key it carries at attach.
            out.fill(None);
            return Ok(false);
        };
        let uncovered =
            self.with_columns_charge(columns, || columns.point_batch(ts, ids, kid, out))?;
        for index in uncovered {
            out[index] = self.node_prop_row(ids[index], ts, kid)?;
        }
        Ok(true)
    }

    /// The columnar scan's chunk column for a batch (ADR-0734 point 3):
    /// `None` when no tier is attached or it cannot answer the whole batch,
    /// so the scan builds the column from the compact records. The key is
    /// already interned by the caller, which resolved it against the plan.
    pub(crate) fn columnar_scan_column(
        &self,
        kid: u32,
        ids: &[NodeId],
        ts: u64,
    ) -> Result<Option<Column>> {
        let Some(columns) = self.columns() else {
            return Ok(None);
        };
        self.with_columns_charge(columns, || columns.column(ts, ids, kid))
    }

    /// The batch's row groups with the zones of `keys` (ADR-0734 point 4):
    /// `None` when no tier is attached, a key is not carried, or the batch is
    /// not served. Each touched group's positions in `ids` and one zone per
    /// key, read from the tier's statistics — no column data is decoded.
    pub(crate) fn columnar_zone_groups(
        &self,
        ids: &[NodeId],
        keys: &[&str],
        ts: u64,
    ) -> Result<Option<Vec<ZoneGroup>>> {
        let Some(columns) = self.columns() else {
            return Ok(None);
        };
        let mut kids = Vec::with_capacity(keys.len());
        for key in keys {
            // An uninterned key is carried by no part; with no fact for it
            // the whole zone request declines (pruning is best-effort).
            let Some(kid) = self.interner.get_id(key) else {
                return Ok(None);
            };
            kids.push(kid);
        }
        self.with_columns_charge(columns, || columns.zone_groups(ts, ids, &kids))
    }

    /// Stream the attached tier's row groups at `ts`, the requested promoted
    /// columns decoded for each (ADR-0734 point 8's builder view). `false`
    /// without a tier.
    pub(crate) fn stream_source_rows(
        &self,
        ts: u64,
        keys: &[u32],
        visit: &mut dyn FnMut(&ColumnGroup<'_>) -> Result<()>,
    ) -> Result<bool> {
        let Some(columns) = self.columns() else {
            return Ok(false);
        };
        self.with_columns_charge(columns, || columns.stream(ts, keys, visit))?;
        Ok(true)
    }

    /// Stream the tier's row groups and visit every row a streamed builder
    /// reads (ADR-0734 point 8): the row's id is in `candidates` (`None` =
    /// every id the tier holds), the tier still serves it at the commit's
    /// snapshot, its live version is the restore's base row
    /// (`RESTORED_XMIN`), and it carries `label` when one is given (`None` =
    /// the `*` pair's any-label bucket). The one covered-row gate the index,
    /// statistics, census and constraint builders share. `visit` answers
    /// whether it answered the row; only an answered row enters the returned
    /// set, so a group the builder declines keeps its rows on the compact
    /// walk.
    ///
    /// Returns the ids the tier answered — the builder walks every other
    /// candidate from the compact records — or `None` when no tier is
    /// attached or `candidates` is empty.
    pub(crate) fn stream_covered_rows(
        &self,
        candidates: Option<&std::collections::HashSet<NodeId>>,
        label: Option<u32>,
        keys: &[u32],
        mut visit: impl FnMut(&ColumnGroup<'_>, usize, NodeId) -> bool,
    ) -> Result<Option<std::collections::HashSet<NodeId>>> {
        if candidates.is_some_and(std::collections::HashSet::is_empty) {
            return Ok(None);
        }
        let ts = self.commit_ts();
        let mut covered = std::collections::HashSet::new();
        let attached = self.stream_source_rows(ts, keys, &mut |group| {
            for (row, &id) in group.ids().iter().enumerate() {
                if candidates.is_some_and(|ids| !ids.contains(&id)) || !group.served(row) {
                    continue;
                }
                let Some(vers) = self.nodes.get(&id) else {
                    continue;
                };
                let Some(ver) = vers.live() else {
                    continue;
                };
                // A written row's live version is in the compact records;
                // the restore's base row is the tier's.
                if ver.xmin != super::restore::RESTORED_XMIN {
                    continue;
                }
                if label.is_some_and(|label| !ver.live.has_label(label)) {
                    continue;
                }
                if visit(group, row, id) {
                    covered.insert(id);
                }
            }
            Ok(())
        })?;
        Ok(attached.then_some(covered))
    }

    /// The interned ids of every promoted key the attached tier carries —
    /// the key set each builder's stream decodes when it reads all of them.
    pub(crate) fn promoted_key_ids(&self) -> Vec<u32> {
        self.columns()
            .map_or_else(Vec::new, |columns| columns.keys())
    }

    /// One restored row's promoted cells from the attached tier — the one
    /// batch read the whole-node materialization, the key-set read and the
    /// copy-on-write share (ADR-0734's whole-node item): one locate and one
    /// scan per row whatever the key count. Empty when no tier is attached or
    /// it does not hold the row.
    fn promoted_row_cells(&self, id: NodeId) -> Result<PromotedCells> {
        let Some(columns) = self.columns() else {
            return Ok(Vec::new());
        };
        Ok(self
            .with_columns_charge(columns, || columns.row_keys(self.commit_ts(), id))?
            .unwrap_or_default())
    }

    /// Whether the attached tier carries `key` — the keys a store-on restore
    /// leaves out of the compact records (ADR-0734 point 8), so a read of the
    /// raw live record cannot answer them.
    pub(crate) fn promotes_property(&self, key: &str) -> bool {
        self.columns().is_some_and(|columns| {
            self.interner
                .get_id(key)
                .is_some_and(|kid| columns.carries(kid))
        })
    }

    /// One promoted cell read from the attached tier. `None` when no tier is
    /// attached or the key is promoted nowhere. A decode failure is the typed
    /// storage error it is (ADR-0734 point 8) — after the drop there is no
    /// compact record left to answer the key.
    fn promoted_point(&self, id: NodeId, kid: u32) -> Result<Option<Value>> {
        let Some(columns) = self.columns() else {
            return Ok(None);
        };
        if !columns.carries(kid) {
            return Ok(None);
        }
        self.with_columns_charge(columns, || columns.point(self.commit_ts(), id, kid))
    }

    /// The promoted cell of one restored version: a version born at
    /// [`RESTORED_XMIN`](super::restore::RESTORED_XMIN) holds its promoted
    /// properties only in the attached tier; a version any write created
    /// carries its full row in the compact records, a delete included, so it
    /// never reads the tier (a deleted promoted key must not resurrect).
    pub(crate) fn promoted_restored_value(
        &self,
        id: NodeId,
        kid: u32,
        xmin: u64,
    ) -> Result<Option<Value>> {
        if xmin != super::restore::RESTORED_XMIN {
            return Ok(None);
        }
        self.promoted_point(id, kid)
    }

    /// Merge the tier's promoted keys into a materialized node read of a
    /// restored version — the `to_node` / export / checkpoint-writer path. A
    /// key the compact record already carries keeps its value (the record is
    /// the written row's authority, the tier fills what it left out).
    pub(crate) fn merge_promoted_node(
        &self,
        id: NodeId,
        xmin: u64,
        mut node: relate_core::Node,
    ) -> Result<relate_core::Node> {
        if xmin != super::restore::RESTORED_XMIN {
            return Ok(node);
        }
        for (kid, value) in self.promoted_row_cells(id)? {
            let Some(value) = value else {
                continue;
            };
            let key = self.interner.get(kid);
            if node.properties.contains_key(&key) {
                continue;
            }
            std::sync::Arc::make_mut(&mut node.properties).insert(key.to_string(), value);
        }
        Ok(node)
    }

    /// Merge the tier's promoted keys into a chain's materialized rows — the
    /// checkpoint GC's view of each version (ADR-0734 point 8). A dead
    /// restored version holds its promoted values only in the tier, so the
    /// index keys it carried cannot be pruned from the compact row alone; a
    /// written version passes through untouched.
    pub(crate) fn merge_promoted_rows(
        &self,
        id: NodeId,
        rows: Vec<(u64, relate_core::Node)>,
    ) -> Result<Vec<relate_core::Node>> {
        rows.into_iter()
            .map(|(xmin, node)| self.merge_promoted_node(id, xmin, node))
            .collect()
    }

    /// Push every promoted key the tier holds a value for onto a restored
    /// row's key set — the `keys(n)` / property-iteration path.
    pub(crate) fn push_promoted_keys(
        &self,
        id: NodeId,
        xmin: u64,
        mut keys: Vec<String>,
    ) -> Result<Vec<String>> {
        if xmin != super::restore::RESTORED_XMIN {
            return Ok(keys);
        }
        for (kid, value) in self.promoted_row_cells(id)? {
            if value.is_none() {
                continue;
            }
            let key = self.interner.get(kid);
            if keys.iter().any(|present| present == &*key) {
                continue;
            }
            keys.push(key.to_string());
        }
        Ok(keys)
    }

    /// Merge the tier's promoted keys into a copy-on-write live record
    /// (ADR-0734 point 6): a write copies the node's full row into the live
    /// tier, so the written record shadows the base row for every key — a
    /// later `SET n.key = null` must remove the value, not leave the
    /// loader-dropped absence for the tier to fill again.
    pub(crate) fn merge_promoted_live(
        &self,
        id: NodeId,
        mut live: crate::store::LiveNode,
    ) -> Result<crate::store::LiveNode> {
        for (kid, value) in self.promoted_row_cells(id)? {
            let Some(value) = value else {
                continue;
            };
            if live.props.get(kid).is_some() {
                continue;
            }
            live.props.set(kid, value);
        }
        Ok(live)
    }
}

impl Graph {
    /// [`Self::node_prop_at`] with the key already interned.
    pub(crate) fn node_prop_id_at(&self, id: NodeId, ts: u64, kid: u32) -> Result<Option<Value>> {
        self.node_prop_row(id, ts, kid)
    }

    /// [`Self::rel_prop_at`] with the key already interned.
    ///
    /// Invariant: `key` is the name whose interned id is `kid`. The id
    /// serves a map-form payload, but a `Triple` payload stores its three
    /// properties as typed fields rather than by id, so it still matches on
    /// the key text.
    pub(crate) fn rel_prop_id_at(&self, id: RelId, ts: u64, key: &str, kid: u32) -> Option<Value> {
        self.rels.get(&id).and_then(|vers| {
            visible_version(&vers, ts).and_then(|v| v.live.payload.get_by_id(key, kid))
        })
    }

    /// The compact records' point read: the version visible at `ts`, whose
    /// promoted key a restored row (born at `RESTORED_XMIN`) reads from the
    /// attached tier.
    pub(crate) fn node_prop_row(&self, id: NodeId, ts: u64, kid: u32) -> Result<Option<Value>> {
        let Some(vers) = self.nodes.get(&id) else {
            return Ok(None);
        };
        let Some(ver) = visible_version(&vers, ts) else {
            return Ok(None);
        };
        self.prop_for_version(id, &ver, kid)
    }

    /// One visible version's value for `kid`, serving a promoted key from the
    /// attached tier when a restored version's compact record no longer holds
    /// it (ADR-0734 point 8). A version any write created carries its full
    /// row — a promoted-key delete included — so the tier is never consulted
    /// for it.
    pub(in crate::graph) fn prop_for_version(
        &self,
        id: NodeId,
        ver: &super::chain::VerRef<'_, crate::store::LiveNode>,
        kid: u32,
    ) -> Result<Option<Value>> {
        if let Some(value) = ver.live.prop_by_id(kid) {
            return Ok(Some(value));
        }
        self.promoted_restored_value(id, kid, ver.xmin)
    }

    /// Hand every attached tier the rows this commit changed (ADR-0734 point
    /// 6). Runs inside the publication close, after the commit's versions are
    /// visible in the compact records and before the commit timestamp becomes
    /// visible to readers. Aborted writes never reach here — `abort_write`
    /// clears the pending set without publishing.
    pub(in crate::graph) fn publish_commit(&self, ts: u64) {
        let ids: Vec<NodeId> = std::mem::take(&mut *self.feed_pending.lock().unwrap())
            .into_iter()
            .collect();
        if ids.is_empty() {
            // The pending set drained above, so a later attach never
            // receives a stale backlog.
            return;
        }
        if let Some(columns) = self.columns() {
            self.with_columns_charge(columns, || columns.on_publication(ts, &ids));
        }
    }
}
