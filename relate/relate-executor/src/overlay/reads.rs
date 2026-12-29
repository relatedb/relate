//! Point reads of one node or relationship through the write overlay: a
//! scratch deletion hides the element, a scratch copy answers for it, and
//! otherwise the snapshot at `snapshot_ts` does.

use std::collections::HashMap;
use std::sync::Arc;

use relate_core::{Node, NodeId, RelId, Relationship, Result, Value};
use relate_ir::Direction;
use relate_names::{PropKeyId, Token};

use super::{ExecGraph, WriteScratch};
use crate::store::ValueRef;

// The ids the chunk prefetch materialized into a whole-node map — the
// test-hook counter proving a one-row chunk builds no map (its item read is
// that same single whole-node read).
#[cfg(feature = "test-hooks")]
thread_local! {
    static PREFETCHED_IDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The number of ids the chunk prefetch materialized since the last call — a
/// test hook for the facade's differential tests.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn take_prefetched_ids() -> usize {
    PREFETCHED_IDS.with(|count| count.replace(0))
}

// The ids the whole-node batch read has served — the test counter proving a
// store-off statement reads each row's node directly, never through a batch
// read. Process-wide because the read may run on a lane worker; the tests
// that take it run in a binary of their own, so no sibling's reads can land
// in the window.
#[cfg(feature = "test-hooks")]
static NODES_BATCH_READS: relate_core::atomic64::AtomicU64 =
    relate_core::atomic64::AtomicU64::new(0);

/// Take the whole-node batch read's id count, resetting it — the test
/// reader.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn take_nodes_batch_reads() -> u64 {
    NODES_BATCH_READS.swap(0, std::sync::atomic::Ordering::Relaxed)
}

/// One candidate node as the scan-predicate check reads it: the write
/// scratch's materialized copy (string-keyed), or the snapshot's live
/// record (interned ids). The two arms carry the same facts — labels and
/// one-slot property reads — each keyed the way its storage is keyed, so
/// the predicate evaluation is spelled once over both.
pub(crate) enum ScanNode<'a> {
    Scratch(&'a Node),
    Live(&'a crate::store::LiveNode, &'a crate::store::Interner),
}

impl ScanNode<'_> {
    /// Whether the node carries `label`, by the interned `lid` on the
    /// live record and by the string on the scratch copy.
    pub(crate) fn has_label(&self, label: &str, lid: Option<relate_names::LabelId>) -> bool {
        match self {
            Self::Scratch(n) => n.labels().iter().any(|l| l == label),
            Self::Live(live, interner) => lid.is_some_and(|lid| live.has_label(interner, lid)),
        }
    }

    /// The node's `key` property, null when absent — the same read
    /// `eval::prop` makes of a bound node, resolved through the interned
    /// `kid` on the live record and the string on the scratch copy.
    pub(crate) fn prop(&self, key: &str, kid: Option<PropKeyId>) -> Value {
        match self {
            Self::Scratch(n) => n.properties().get(key).cloned().unwrap_or(Value::Null),
            Self::Live(live, _) => kid
                .and_then(|kid| live.props.view().get(kid))
                .map_or(Value::Null, |v| v.to_owned()),
        }
    }

    /// The node's `key` property by reference, `None` when absent — the
    /// borrowed form of [`ScanNode::prop`] for the reads that only
    /// inspect the value (the temporal construction borrows its argument,
    /// the padded-ISO fast path parses a `&str`), so the per-candidate
    /// gate never clones the stored string. The caller's `check` closure
    /// runs inside the one store read the gate opened, so the borrow
    /// outlives the check.
    pub(crate) fn prop_value(&self, key: &str, kid: Option<PropKeyId>) -> Option<ValueRef<'_>> {
        match self {
            Self::Scratch(n) => n.properties().get(key).map(ValueRef::from),
            Self::Live(live, _) => kid.and_then(|kid| live.props.view().get(kid)),
        }
    }
}

/// What the overlay scratch says about one element (ADR-0016). Every point
/// read below starts from this prologue: a scratch deletion hides the
/// element, a scratch copy answers for it, and scratch silence falls
/// through to the committed snapshot at `snapshot_ts`.
enum ScratchAnswer<T> {
    /// The scratch deleted the element: the read answers "gone".
    Deleted,
    /// The scratch holds the element's copy, which answered the read.
    Answered(T),
    /// The scratch says nothing: read the snapshot.
    Snapshot,
}

impl<T> ScratchAnswer<T> {
    /// Resolve the prologue into the read's answer: `deleted` when the
    /// scratch hid the element, the scratch copy's answer when it spoke,
    /// and `snapshot()` otherwise.
    fn resolve(self, deleted: T, snapshot: impl FnOnce() -> T) -> T {
        match self {
            Self::Deleted => deleted,
            Self::Answered(answer) => answer,
            Self::Snapshot => snapshot(),
        }
    }

    /// [`Self::resolve`] for a snapshot arm that can fail — a property
    /// read that decodes the attached store (ADR-0726). The scratch's
    /// answers are infallible; only the snapshot read carries the typed
    /// storage error.
    fn resolve_result(self, deleted: T, snapshot: impl FnOnce() -> Result<T>) -> Result<T> {
        match self {
            Self::Deleted => Ok(deleted),
            Self::Answered(answer) => Ok(answer),
            Self::Snapshot => snapshot(),
        }
    }
}

/// The live label set for a node id — the states the node-label
/// readers distinguish, answered by the layer that owns the overlay
/// facts. The overlay-visible set when a node-touching write overlay
/// is attached (the scratch copy's labels when the overlay holds the
/// node, else the store's entry; a scratch deletion never reaches this
/// read — the deleted-entity classification ahead of it refuses or
/// empties first), the caller's own-value answer for a synthesized
/// virtual id or for no node-touching overlay, and the broken-payload
/// state for a real id the store holds no entry for.
pub(crate) enum LiveLabels {
    /// The overlay-visible label set: the scratch copy's when the write
    /// overlay holds the node, else the store's entry.
    Stored(Vec<String>),
    /// Either no write overlay is attached or the id is a synthesized
    /// virtual entity: the caller answers from its own value.
    OwnValue,
    /// The store holds no entry for a real id — a broken payload.
    NoEntry,
}

impl ExecGraph<'_> {
    /// The node side of the visibility prologue: `read` answers from the
    /// scratch's copy of `id` when it holds one.
    fn node_prologue<T>(&self, id: NodeId, read: impl FnOnce(&Node) -> T) -> ScratchAnswer<T> {
        if let Some(cell) = self.scratch {
            let s = cell.borrow();
            if s.batch.deleted_nodes.contains(&id) {
                return ScratchAnswer::Deleted;
            }
            if let Some(n) = s.batch.nodes.get(&id) {
                return ScratchAnswer::Answered(read(n));
            }
        }
        ScratchAnswer::Snapshot
    }

    /// The relationship side of the visibility prologue: `read` answers
    /// from the scratch's copy of `id` when it holds one.
    fn rel_prologue<T>(
        &self,
        id: RelId,
        read: impl FnOnce(&Relationship) -> T,
    ) -> ScratchAnswer<T> {
        if let Some(cell) = self.scratch {
            let s = cell.borrow();
            if s.batch.deleted_rels.contains(&id) {
                return ScratchAnswer::Deleted;
            }
            if let Some(r) = s.batch.rels.get(&id) {
                return ScratchAnswer::Answered(read(r));
            }
        }
        ScratchAnswer::Snapshot
    }

    pub fn node(&self, id: NodeId) -> Option<Node> {
        self.node_prologue(id, |n| Some(n.clone()))
            .resolve(None, || self.node_snapshot(id))
    }

    /// The snapshot arm of [`Self::node`]: the compact record with the attached
    /// store's carried cells merged over a served row, so a promoted key the
    /// loader stripped is answered by the store. A row the current chunk
    /// prefetched ([`Self::prefetch_nodes`]) answers from that map, so a
    /// `properties(var)`/`keys(var)` item's per-row read costs no second
    /// whole-node batch read — the one read per row the prefetch already made.
    fn node_snapshot(&self, id: NodeId) -> Option<Node> {
        if let Some(node) = self.prefetched_node(id) {
            return node;
        }
        if self.base.serving_store(self.snapshot_ts()).is_some() {
            self.base
                .node_full(id, self.snapshot_ts())
                .expect("the attached store decodes a visible row")
        } else {
            self.base.node_at(id, self.snapshot_ts())
        }
    }

    /// Existence check without materializing the node. The profiled hot path
    /// (`node` clones the full `Node` — labels + property map) makes this the
    /// common-case read in a write statement; callers that only need to know
    /// a node is present must not pay for its properties.
    pub fn node_exists(&self, id: NodeId) -> bool {
        self.node_prologue(id, |_| true)
            .resolve(false, || self.base.node_visible_at(id, self.snapshot_ts()))
    }

    /// Label ids without materializing properties. Returns owned label
    /// strings; callers that only compare labels pay no property map clone.
    pub fn node_labels(&self, id: NodeId) -> Option<Vec<String>> {
        self.node_prologue(id, |n| Some(n.labels().to_vec()))
            .resolve(None, || self.base.node_labels_at(id, self.snapshot_ts()))
    }

    /// The live label set for a node id — the one overlay-gated read
    /// the node-label readers share, answering [`LiveLabels`] so the
    /// gate lives with the facts it guards and no two states share a
    /// variant. The gate is the overlay's presence, not the current
    /// batch's occupancy: a per-batch commit rebases the batch clear
    /// while the view keeps answering through it, so occupancy would
    /// read stale.
    pub(crate) fn live_node_labels(&self, id: NodeId) -> LiveLabels {
        if !self.has_write_overlay() || relate_core::is_virtual_id(id) {
            return LiveLabels::OwnValue;
        }
        self.node_labels(id)
            .map_or(LiveLabels::NoEntry, LiveLabels::Stored)
    }

    pub fn rel(&self, id: RelId) -> Option<Relationship> {
        self.rel_prologue(id, |r| Some(r.clone()))
            .resolve(None, || self.base.rel_at(id, self.snapshot_ts()))
    }

    pub(crate) fn refreshed_node(&self, id: NodeId) -> Option<Node> {
        match self.node_prologue(id, Clone::clone) {
            ScratchAnswer::Deleted => Some(Node::new(
                id,
                Arc::new(Vec::new()),
                crate::store::empty_properties(),
            )),
            ScratchAnswer::Answered(fresh) => Some(fresh),
            ScratchAnswer::Snapshot => None,
        }
    }

    pub(crate) fn refreshed_rel(
        &self,
        id: RelId,
        start: NodeId,
        end: NodeId,
        rel_type: &str,
    ) -> Option<Relationship> {
        match self.rel_prologue(id, Clone::clone) {
            ScratchAnswer::Deleted => Some(Relationship::new(
                id,
                start,
                end,
                rel_type.to_string(),
                crate::store::empty_properties(),
            )),
            ScratchAnswer::Answered(fresh) => Some(fresh),
            ScratchAnswer::Snapshot => None,
        }
    }

    pub fn rel_ends(&self, id: RelId) -> Option<(NodeId, NodeId)> {
        self.rel_prologue(id, |r| Some((r.start, r.end)))
            .resolve(None, || self.base.rel_ends_at(id, self.snapshot_ts()))
    }

    pub fn hop(&self, current: NodeId, rid: RelId, dir: Direction) -> Option<NodeId> {
        let (start, end) = self.rel_ends(rid)?;
        crate::store::hop_other(current, start, end, dir)
    }

    /// One past the largest node id this view can show: committed ids are
    /// below the graph's counter, and a write view's scratch-created ids
    /// come from the scratch's own counter (seeded from the graph's, then
    /// advanced independently), so the bound is the larger of the two. A
    /// dense per-node table sized to it never misses a node.
    pub(crate) fn node_id_bound(&self) -> NodeId {
        self.id_bound(self.base.next_node_id(), |s| &s.node_id_alloc)
    }

    /// The relationship half of [`Self::node_id_bound`].
    pub(crate) fn rel_id_bound(&self) -> RelId {
        self.id_bound(self.base.next_rel_id(), |s| &s.rel_id_alloc)
    }

    /// Whether `id` names a node a committed write deleted before this
    /// view's snapshot (an earlier `CALL { … } IN TRANSACTIONS` batch): an
    /// id the allocators issued that the view no longer shows and the
    /// current batch did not delete. A non-issued id is a broken payload,
    /// never a deleted node.
    pub(crate) fn is_committed_deleted_node(&self, id: NodeId) -> bool {
        (0..self.node_id_bound()).contains(&id)
            && matches!(self.node_prologue(id, |_| ()), ScratchAnswer::Snapshot)
            && !self.base.node_visible_at(id, self.snapshot_ts())
    }

    /// The relationship half of [`Self::is_committed_deleted_node`].
    pub(crate) fn is_committed_deleted_rel(&self, id: RelId) -> bool {
        (0..self.rel_id_bound()).contains(&id)
            && matches!(self.rel_prologue(id, |_| ()), ScratchAnswer::Snapshot)
            && !self.base.rel_visible_at(id, self.snapshot_ts())
    }

    fn id_bound(
        &self,
        committed: i64,
        alloc: impl FnOnce(&WriteScratch) -> &relate_core::atomic64::AtomicU64,
    ) -> i64 {
        match self.scratch {
            None => committed,
            Some(cell) => {
                let scratch = alloc(&cell.borrow()).load(std::sync::atomic::Ordering::Relaxed);
                committed
                    .max(i64::try_from(scratch).expect("the scratch id counter stops at i64::MAX"))
            }
        }
    }

    /// Plan-time label cardinality estimate (ADR-0218), forwarded for the
    /// exec layer's pattern-start estimates (ADR-0351).
    pub fn label_count(&self, label: &str) -> u64 {
        self.base.label_count(label)
    }

    /// Existence check without materializing the relationship.
    pub fn rel_exists(&self, id: RelId) -> bool {
        self.rel_prologue(id, |_| true)
            .resolve(false, || self.base.rel_visible_at(id, self.snapshot_ts()))
    }

    /// The type name shared (`Arc<str>` — one refcount bump off the
    /// store's interned name; the batch record's copy is the only
    /// allocation, and only when the rel is scratch). The selector's
    /// per-walk type reads ride this, never the `String` clone.
    pub fn rel_type_shared(&self, id: RelId) -> Option<Arc<str>> {
        self.rel_prologue(id, |r| Some(Arc::from(r.rel_type())))
            .resolve(None, || {
                self.base.rel_type_name_shared(id, self.snapshot_ts())
            })
    }

    /// Type name without materializing the relationship's property map.
    pub fn rel_type(&self, id: RelId) -> Option<String> {
        self.rel_prologue(id, |r| Some(r.rel_type().to_string()))
            .resolve(None, || {
                self.base
                    .rel_stub_at(id, self.snapshot_ts())
                    .map(|r| r.rel_type().to_string())
            })
    }

    pub fn node_stub(&self, id: NodeId) -> Option<Node> {
        self.node_prologue(id, |n| {
            Some(Node::new(
                n.id,
                Arc::clone(n.labels_arc()),
                crate::store::empty_properties(),
            ))
        })
        .resolve(None, || self.base.node_stub_at(id, self.snapshot_ts()))
    }

    pub fn rel_stub(&self, id: RelId) -> Option<Relationship> {
        self.rel_prologue(id, |r| {
            Some(Relationship::new(
                r.id,
                r.start,
                r.end,
                r.rel_type().to_string(),
                crate::store::empty_properties(),
            ))
        })
        .resolve(None, || self.base.rel_stub_at(id, self.snapshot_ts()))
    }

    pub fn node_prop(&self, id: NodeId, key: &str) -> Result<Option<Value>> {
        self.node_prologue(id, |n| n.properties().get(key).cloned())
            .resolve_result(None, || match self.base.interned_id(key) {
                Some(kid) => self.node_prop_snapshot(id, kid),
                None => Ok(None),
            })
    }

    /// The plan token as this view must read it — the one rebase policy
    /// every token domain reads (ADR-0541 × ADR-0210): an `Absent` token
    /// records a plan-time fact, the store had never interned the name,
    /// and a `CALL { … } IN TRANSACTIONS` statement's own batch commits
    /// intern names mid-statement, after the plan resolved them but
    /// before its later parts read. A scratch rebased past this view's
    /// admission pin — the state only those mid-statement commits
    /// produce — therefore turns `Absent` into `Unresolved`, so the
    /// caller's by-name lookup answers it; every other view keeps the
    /// plan's answer (a view reading at its own pin cannot see data
    /// committed after it). `Id` passes through: the interner is
    /// append-only, so a plan-time id stays the name's id. The label
    /// twin of this re-check is [`Self::node_has_uninterned_label`].
    pub(crate) fn live_token<K>(&self, token: Token<K>) -> Token<K> {
        match token {
            Token::Absent if self.snapshot_ts() != self.pinned_ts => Token::Unresolved,
            other => other,
        }
    }

    /// The store id a plan-resolved property-key token names (ADR-0541):
    /// the token through [`Self::live_token`]'s rebase policy, then the
    /// documented `Token::id_or_else` dispatch with the base's by-name
    /// lookup.
    pub(crate) fn prop_key_id_resolved(
        &self,
        text: &str,
        token: Token<PropKeyId>,
    ) -> Option<PropKeyId> {
        self.live_token(token)
            .id_or_else(|| self.base.prop_key_id(text))
    }

    /// [`Self::node_prop`] reading a plan-resolved key: no interner lookup
    /// per call on the snapshot arm. An `Unresolved` key resolves by name
    /// through [`Self::prop_key_id_resolved`] and an `Absent` one answers `None` without a store
    /// read — unless the scratch was rebased past this view's pin
    /// ([`Self::prop_key_id_resolved`]); the scratch arm is string-keyed
    /// either way.
    pub(crate) fn node_prop_resolved(
        &self,
        id: NodeId,
        (name, token): &relate_names::NamedToken<PropKeyId>,
    ) -> Result<Option<Value>> {
        name.with_str(|text| {
            self.node_prologue(id, |n| n.properties().get(text).cloned())
                .resolve_result(None, || match self.prop_key_id_resolved(text, *token) {
                    Some(kid) => self.node_prop_snapshot(id, kid),
                    None => Ok(None),
                })
        })
    }

    /// [`Self::node_prop_resolved`] compared with `want` under
    /// [`Value::eq_non_null`], without building an owned value on the
    /// snapshot arm: `false` for a missing node or key. The one admission
    /// read of a property-map match.
    pub(crate) fn node_prop_eq(
        &self,
        id: NodeId,
        key: &relate_names::NamedToken<PropKeyId>,
        want: &Value,
    ) -> Result<bool> {
        let (name, token) = key;
        name.with_str(|text| {
            self.node_prologue(id, |n| {
                n.properties()
                    .get(text)
                    .is_some_and(|v| v.eq_non_null(want))
            })
            .resolve_result(false, || {
                let Some(kid) = self.prop_key_id_resolved(text, *token) else {
                    return Ok(false);
                };
                let store = self.resolved_store().map(|store| store.as_ref());
                if let Some(hit) =
                    self.base
                        .node_prop_eq_row(store, id, self.snapshot_ts(), kid, want)
                {
                    return Ok(hit);
                }
                Ok(self
                    .node_prop_snapshot(id, kid)?
                    .is_some_and(|stored| stored.eq_non_null(want)))
            })
        })
    }

    /// One snapshot property read through the statement-resolved store
    /// (ADR-0665 A/B): the store handle resolves once per statement, so a
    /// read pays one `carries` check and one `point` dispatch — the
    /// per-read gate's resolution is not paid here. The seam's one
    /// resolution (`point_through`) answers: a declined key and a store
    /// miss both fall to the compact records.
    fn node_prop_snapshot(&self, id: NodeId, kid: PropKeyId) -> Result<Option<Value>> {
        self.base.point_through(
            self.resolved_store().map(|store| store.as_ref()),
            self.snapshot_ts(),
            id,
            kid,
        )
    }

    /// Batched property read for candidate nodes `ids` and plan-resolved `(name, token)`.
    ///
    /// If an uncommitted write overlay exists, reads fall back directly through
    /// scratch and MVCC row records to ensure uncommitted updates are never bypassed.
    /// Otherwise dispatches to the resolved attached store when available and carried.
    pub(crate) fn node_prop_batch(
        &self,
        ids: &[NodeId],
        (name, token): &relate_names::NamedToken<PropKeyId>,
        out: &mut [Option<Value>],
    ) -> Result<()> {
        relate_core::invariant_eq!(
            ids.len(),
            out.len(),
            "ids and out lengths must match for node_prop_batch"
        );
        let read = name.with_str(|text| {
            if self.has_write_overlay() {
                for (i, &id) in ids.iter().enumerate() {
                    out[i] = self.node_prop(id, text)?;
                }
                return Ok(());
            }
            let Some(kid) = self.prop_key_id_resolved(text, *token) else {
                out.fill(None);
                return Ok(());
            };
            // The batch-first shape: the attached store answers the whole
            // chunk as one values-only column (each touched group's chunk
            // read once, only the requested cells decoded); a decline or an
            // absent store falls to the compact records, which answer the
            // chunk under ONE read guard (`Graph::read_rows`) — a guard per
            // row is what the point path costs, and a whole chunk must not
            // pay it (the aggregate folds read a property per row of the
            // population).
            let store = self.resolved_store().map(|store| store.as_ref());
            let ts = self.snapshot_ts();
            if let Some(store) = store.filter(|store| store.carries(kid)) {
                if let Some(column) = store.slice(ts, ids, kid)? {
                    for (i, slot) in out.iter_mut().enumerate() {
                        *slot = match column.value_at(i) {
                            Value::Null => None,
                            value => Some(value),
                        };
                    }
                    return Ok(());
                }
            }
            // The store's batched row read answers where the values-only
            // column declined (a committed delta overlay, an id outside the
            // store's parts): one row group read per touched group, the
            // delta's versions merged per row — a point read per id would
            // decode its row group per candidate. An absent store and an
            // uncarried key read the compact records the same way.
            self.base.point_batch_through(store, ts, ids, kid, out)?;
            Ok(())
        });
        // The batch's decode growth lands on the statement's store charge
        // (ADR-1065 point 9), once per batch.
        self.charge_store_batch()?;
        read
    }

    /// Batched interned `RelTypeId` lookup for a morsel of committed
    /// relationship ids (ADR-1049). Callers must guard `!self.has_write_overlay()`.
    pub(crate) fn rel_type_ids_batch(
        &self,
        ids: &[RelId],
        out: &mut [Option<relate_names::RelTypeId>],
    ) {
        relate_core::invariant_eq!(
            ids.len(),
            out.len(),
            "ids and out lengths must match for rel_type_ids_batch"
        );
        self.base.rel_type_ids_batch(ids, self.snapshot_ts(), out);
    }

    /// Resolve an interned `RelTypeId` to its shared `Arc<str>` name (refcount
    /// bump only, ADR-1049).
    pub(crate) fn rel_type_name(&self, tid: relate_names::RelTypeId) -> Arc<str> {
        self.base.rel_type_name(tid)
    }

    /// [`Self::node_prop_batch`] for every key of `keys`, into the matching
    /// buffer of `outs` (each `ids.len()` long): the records are opened
    /// once for the whole batch ([`Graph::point_batches_through`]), and the
    /// attached store answers each key it carries with its typed column.
    pub(crate) fn node_prop_batches(
        &self,
        ids: &[NodeId],
        keys: &[relate_names::NamedToken<PropKeyId>],
        outs: &mut [Vec<Option<Value>>],
        home: &mut crate::graph::ViewScratch,
    ) -> Result<()> {
        relate_core::invariant_eq!(keys.len(), outs.len(), "one out buffer per key");
        if self.has_write_overlay() {
            for (key, out) in keys.iter().zip(outs.iter_mut()) {
                self.node_prop_batch(ids, key, out)?;
            }
            return Ok(());
        }
        let kids: Vec<Option<PropKeyId>> = keys
            .iter()
            .map(|(name, token)| name.with_str(|text| self.prop_key_id_resolved(text, *token)))
            .collect();
        let read = self.base.point_batches_through(
            self.resolved_store().map(|store| store.as_ref()),
            self.snapshot_ts(),
            ids,
            &kids,
            outs,
            home,
        );
        // The batch's decode growth lands on the statement's store charge
        // (ADR-1065 point 9), once per batch.
        self.charge_store_batch()?;
        read
    }

    /// One property of `ids` gathered into a typed column
    /// ([`crate::store::gather`]). Declines (`None`) under an uncommitted
    /// write overlay, for a key no record holds, and when an attached store
    /// carries the key, so callers fall back to `node_prop_batch`.
    pub(crate) fn node_prop_gather<T: crate::store::Fixed>(
        &self,
        ids: &[NodeId],
        key: &relate_names::NamedToken<PropKeyId>,
    ) -> Option<crate::store::Gathered<T>> {
        self.with_packed_key(key, |store, ts, kid| {
            self.base.gather_through(store, ts, ids, kid)
        })
    }

    /// One property of `ids` gathered into string blocks borrowed from the
    /// records ([`crate::store::StrBlock`]); declines (`None`) exactly where
    /// [`Self::node_prop_gather`] does.
    pub(crate) fn node_prop_str_blocks(
        &self,
        ids: &[NodeId],
        key: &relate_names::NamedToken<PropKeyId>,
        read: impl FnMut(usize, &crate::store::StrBlock<'_>),
    ) -> Option<()> {
        self.with_packed_key(key, |store, ts, kid| {
            self.base
                .visit_str_blocks_through(store, ts, ids, kid, read)
        })
    }

    /// The preamble the packed reads share: runs `read(store, snapshot ts,
    /// key id)` unless a write overlay is open or the key is unknown, in
    /// which case it declines (`None`).
    fn with_packed_key<R>(
        &self,
        (name, token): &relate_names::NamedToken<PropKeyId>,
        read: impl FnOnce(Option<&dyn crate::graph::PropStore>, u64, PropKeyId) -> Option<R>,
    ) -> Option<R> {
        if self.has_write_overlay() {
            return None;
        }
        name.with_str(|text| {
            let kid = self.prop_key_id_resolved(text, *token)?;
            read(
                self.resolved_store().map(|store| store.as_ref()),
                self.snapshot_ts(),
                kid,
            )
        })
    }

    /// [`Graph::visit_slots_through`] for one property of `ids`; declines
    /// (`None`) exactly where [`Self::node_prop_gather`] does.
    pub(crate) fn node_prop_visit(
        &self,
        ids: &[NodeId],
        key: &relate_names::NamedToken<PropKeyId>,
        visit: impl FnMut(usize, crate::store::Slot<'_>),
    ) -> Option<()> {
        self.with_packed_key(key, |store, ts, kid| {
            self.base.visit_slots_through(store, ts, ids, kid, visit)
        })
    }

    /// The whole-node batch read (ADR-0726): the base graph's batch with
    /// the attached store's carried cells merged over each served row. A
    /// write overlay shadows the store, so each id is read through the
    /// statement view instead. A single-id read the current chunk prefetched
    /// ([`Self::prefetch_nodes`]) answers from that map, so a
    /// `properties(var)`/`keys(var)` item pays no whole-node batch read per
    /// row.
    pub(crate) fn nodes_batch(&self, ids: &[NodeId]) -> Result<Vec<Option<Node>>> {
        if ids.len() == 1 {
            if let Some(node) = self.prefetched_node(ids[0]) {
                return Ok(vec![node]);
            }
        }
        self.nodes_batch_uncached(ids)
    }

    /// Pre-read a candidate chunk's whole nodes in one whole-node batch read,
    /// so the per-row `properties(var)`/`keys(var)` single-id reads hit this
    /// chunk's map instead of a whole-node batch read each. A later chunk
    /// replaces it. A one-row chunk takes no map at all: the item's per-row
    /// read is that same single whole-node read, so a map here would
    /// materialize the node twice and hold a one-entry `HashMap` for the
    /// statement's whole-node read.
    pub(crate) fn prefetch_nodes(&self, ids: &[NodeId]) -> Result<()> {
        // The prefetch is the attached store's capability: without one the
        // per-row read is the same compact read the map would ride, so the
        // store-off arm keeps no map (the store-free engine's shape).
        if ids.len() < 2 || self.resolved_store().is_none() {
            *self.prefetched_nodes.borrow_mut() = None;
            return Ok(());
        }
        let nodes = self.nodes_batch_uncached(ids)?;
        #[cfg(feature = "test-hooks")]
        PREFETCHED_IDS.with(|count| count.set(count.get() + ids.len()));
        let map: HashMap<NodeId, Option<Node>> = ids.iter().copied().zip(nodes).collect();
        *self.prefetched_nodes.borrow_mut() = Some(map);
        Ok(())
    }

    /// The prefetched node at `id`, or `None` when the current chunk did not
    /// prefetch it. `Some(None)` is the prefetched absent node — answered as a
    /// miss, never a fall-through.
    fn prefetched_node(&self, id: NodeId) -> Option<Option<Node>> {
        self.prefetched_nodes
            .borrow()
            .as_ref()
            .and_then(|map| map.get(&id))
            .cloned()
    }

    /// The base whole-node batch read, bypassing the chunk map.
    fn nodes_batch_uncached(&self, ids: &[NodeId]) -> Result<Vec<Option<Node>>> {
        #[cfg(feature = "test-hooks")]
        NODES_BATCH_READS.fetch_add(ids.len() as u64, std::sync::atomic::Ordering::Relaxed);
        if self.has_write_overlay() {
            return Ok(ids.iter().map(|&id| self.node(id)).collect());
        }
        let nodes = self.base.nodes_batch(self.snapshot_ts(), ids)?;
        // The whole-node batch's decode growth lands on the statement's
        // store charge (ADR-1065 point 9), once per batch.
        self.charge_store_batch()?;
        Ok(nodes)
    }

    /// The attached store's typed columns for one scan batch (ADR-0726):
    /// the plan keys' interned ids resolved once, the store answering the
    /// whole batch or declining. `Ok(None)` when a key was never resolved,
    /// a write overlay shadows the store, or the store declines.
    pub(crate) fn node_scan_columns(
        &self,
        keys: &[relate_names::NamedToken<PropKeyId>],
        ids: &[NodeId],
    ) -> Result<Option<Vec<crate::exec::chunk::Column>>> {
        if self.has_write_overlay() {
            return Ok(None);
        }
        let Some(store) = self.resolved_store() else {
            return Ok(None);
        };
        let mut kids = Vec::with_capacity(keys.len());
        for (name, token) in keys {
            let Some(kid) = name.with_str(|text| self.prop_key_id_resolved(text, *token)) else {
                return Ok(None);
            };
            kids.push(kid);
        }
        let columns = store.columns(self.snapshot_ts(), ids, &kids)?;
        // The batch's decode growth lands on the statement's store charge
        // (ADR-1065 point 9), once per batch — never per read.
        self.charge_store_batch()?;
        Ok(columns)
    }

    /// Evaluate the compiled predicate over `ids`, through the attached
    /// store's mask pushdown (ADR-0726); `consts` are the program's resolved
    /// row-invariant bounds. `false` when a write overlay shadows the store
    /// or the store declines; the caller then runs the row evaluator.
    pub(crate) fn node_filter(
        &self,
        ids: &[NodeId],
        code: &crate::eval::bytecode::NodeBytecode,
        consts: &[Value],
        mask: &mut crate::eval::bytecode::SelectionMask,
    ) -> Result<bool> {
        if self.has_write_overlay() {
            return Ok(false);
        }
        let Some(store) = self.resolved_store() else {
            return Ok(false);
        };
        let answered = store.filter(self.snapshot_ts(), ids, code, consts, mask)?;
        // The pushed filter's decode growth lands on the statement's store
        // charge (ADR-1065 point 9), once per batch.
        self.charge_store_batch()?;
        Ok(answered)
    }

    /// True when every node active in `mask` has a non-null value for `prop`
    /// (requires no uncommitted write overlay).
    pub(crate) fn all_masked_prop_non_null(
        &self,
        ids: &[NodeId],
        mask: &crate::eval::bytecode::SelectionMask,
        (name, token): &relate_names::NamedToken<PropKeyId>,
    ) -> Result<bool> {
        if self.has_write_overlay() {
            return Ok(false);
        }
        let proof = name.with_str(|text| {
            let Some(kid) = self.prop_key_id_resolved(text, *token) else {
                return Ok(false);
            };
            self.base.all_masked_prop_non_null_through(
                self.resolved_store().map(|store| store.as_ref()),
                self.snapshot_ts(),
                ids,
                mask,
                kid,
            )
        });
        // The batched non-null proof's decode growth lands on the
        // statement's store charge (ADR-1065 point 9), once per batch.
        self.charge_store_batch()?;
        proof
    }

    /// [`Self::node_prop_resolved`] for a relationship.
    pub(crate) fn rel_prop_resolved(
        &self,
        id: RelId,
        (name, token): &relate_names::NamedToken<PropKeyId>,
    ) -> Option<Value> {
        name.with_str(|text| {
            self.rel_prologue(id, |r| r.properties().get(text).cloned())
                .resolve(None, || {
                    self.prop_key_id_resolved(text, *token)
                        .and_then(|kid| self.base.rel_prop_id_at(id, self.snapshot_ts(), kid))
                })
        })
    }

    /// The label check for a name the store never interned (`Absent`, or an
    /// interned id missing): no committed node carries it, so only a write
    /// overlay can, by string — `None` for an invisible node.
    pub(crate) fn node_has_uninterned_label(&self, id: NodeId, label: &str) -> Option<bool> {
        if self.has_write_overlay() {
            self.node_has_label(id, label)
        } else {
            Some(false)
        }
    }

    /// The scan-predicate gate's one candidate read: `check` sees the
    /// candidate as a [`ScanNode`] — the scratch copy when the overlay
    /// holds one, else the snapshot's visible live record — and its
    /// verdict settles the candidate. An invisible or scratch-deleted
    /// node rejects without `check` running, the same verdict
    /// `node_exists`-gated paths give.
    pub(crate) fn node_scan_check(
        &self,
        id: NodeId,
        check: impl Fn(ScanNode<'_>) -> Result<bool>,
    ) -> Result<bool> {
        self.node_prologue(id, |n| check(ScanNode::Scratch(n)))
            .resolve(Ok(false), || {
                // A serving store strips the promoted keys from the compact
                // record: read the merged whole node so the predicate sees
                // them. Store-off keeps the borrowed live record.
                if self.base.serving_store(self.snapshot_ts()).is_some() {
                    match self.base.node_full(id, self.snapshot_ts())? {
                        Some(node) => check(ScanNode::Scratch(&node)),
                        None => Ok(false),
                    }
                } else {
                    self.base
                        .with_visible_node(id, self.snapshot_ts(), |live| {
                            check(ScanNode::Live(live, self.base.interner()))
                        })
                        .unwrap_or(Ok(false))
                }
            })
    }

    pub fn rel_prop(&self, id: RelId, key: &str) -> Option<Value> {
        self.rel_prologue(id, |r| r.properties().get(key).cloned())
            .resolve(None, || self.base.rel_prop_at(id, self.snapshot_ts(), key))
    }

    pub fn node_prop_keys(&self, id: NodeId) -> Result<Vec<String>> {
        self.node_prologue(id, |n| n.properties().keys().cloned().collect())
            .resolve_result(Vec::new(), || {
                self.base.node_prop_keys_at(id, self.snapshot_ts())
            })
    }

    pub fn rel_prop_keys(&self, id: RelId) -> Vec<String> {
        self.rel_prologue(id, |r| r.properties().keys().cloned().collect())
            .resolve(Vec::new(), || {
                self.base.rel_prop_keys_at(id, self.snapshot_ts())
            })
    }
}
