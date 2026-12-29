//! The property-store seam at the executor's read boundary (ADR-0665,
//! ADR-0726): the live reads a property representation answers for the
//! executor. The default implementation is the in-memory store's compact
//! live records (ADR-0033); a columnar store implements the same trait, and
//! the engine adapter maps interned key ids at the boundary (ADR-0541).
//!
//! The seam is **batch-first** (ADR-0726): the whole-node read, the typed
//! column read and the pushdowns are the primary shapes, and a point read
//! is a provided batch of one. Every read and pushdown answers
//! [`Result`]: a replacing store cannot report a decode failure as an
//! absent property, and the compact fallback applies only to a key the
//! store does not carry ([`Graph::point_through`]), never to an error.
//!
//! The compact-record reads below ride the packed per-node record layout
//! (ADR-0909): a record's [`PropsView`](crate::store::PropsView) is decoded
//! once per batch and read through [`Slot`](crate::store::Slot)s, so a
//! store-off batch pays one header decode per node and no per-key search.

use std::sync::{Arc, OnceLock};

use relate_core::{NodeId, PropertyMap, Result, Value};
use relate_ir::AggregateKind;
use relate_names::{LabelId, PropKeyId};

use crate::eval::bytecode::{NodeBytecode, SelectionMask};
use crate::exec::chunk::Column;
use crate::exec::TableStorage;

use super::*;

mod batch;
mod records;

pub(super) use records::slot_of;
pub(crate) use records::ViewScratch;

/// Whether a candidate resolution consults the attached store: the
/// ordinary path consults ([`StoreConsult::Consult`]); the equality
/// serve's per-value fallback rides [`StoreConsult::Bypass`] because its
/// one whole-list consult already asked and was declined — a typed
/// policy, not a caller's bare bool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::graph) enum StoreConsult {
    Consult,
    Bypass,
}

/// One row of a batched property read: whether the store serves the row at
/// the read timestamp, and the values of the requested keys in `kids`
/// order (`None` = absent or null). `served = false` is a miss — a row
/// outside the store's snapshot — never a decode failure, which is `Err`.
#[derive(Debug, Clone, Default)]
pub(crate) struct RowRead {
    pub served: bool,
    pub values: Vec<Option<Value>>,
}

/// One aggregate a fold read asks of one column — the aggregate ladder's
/// `min`/`max`/`count` asks and [`PropStore::folds`]'s wire, spelled once
/// (the ladder's items and the store's answer share it; the extremum
/// direction is `Extremum`'s, not a third vocabulary).
#[derive(Clone, Copy)]
pub enum PropFold {
    Count,
    Min,
    Max,
}

impl PropFold {
    /// The extremum direction for `Min`/`Max`, or `None` for `Count`.
    pub(crate) fn extremum(self) -> Option<super::Extremum> {
        match self {
            PropFold::Min => Some(super::Extremum::Min),
            PropFold::Max => Some(super::Extremum::Max),
            PropFold::Count => None,
        }
    }
}

/// The executor-supplied grouping a pushed fold runs per row: no key (one
/// ungrouped group), dense key ids aligned to `ids`, or key values aligned
/// to `ids`. The executor computes every key — the store never evaluates
/// Cypher — so `labels(n)`, `id(n)` and expression keys all reach the
/// store as ordinary keys.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub(crate) enum GroupKeySource<'a> {
    None,
    Ids(&'a [u32]),
    Values(&'a [Value]),
    /// One carried key column the store groups by itself, per row group:
    /// the caller names the column and the store returns each distinct
    /// cell with its aggregate partials ([`PropStore::fold_keyed_column`]).
    /// The caller maps a cell to its Cypher key (the property itself, a
    /// literal `substring` of it, or an expression over it) once per
    /// distinct cell — never per row.
    Column(PropKeyId),
}

/// What one pushed aggregate folds per row: the row itself, one carried
/// property column, or a per-row key count (`size(keys(var))` /
/// `size(keys(properties(var)))`) the encoded columns answer from their
/// validity — every carried column's non-null cells plus the caller's
/// residual key counts, never a materialized property map.
#[cfg_attr(not(feature = "vortex-store"), allow(dead_code))]
#[derive(Debug, Clone, Copy)]
pub(crate) enum PushedOperand {
    /// `count(*)` / `count(node)` / `count(id(node))`: every kept row.
    RowCount,
    /// One property column the store carries.
    Column(PropKeyId),
    /// The row's property-key count: the carried columns' non-null cells
    /// plus the compact residual record's keys ([`FoldRequest::residual_keys`]).
    KeyCount,
}

/// One aggregate a pushed fold computes over one operand, aligned
/// position-wise with the sink's accumulators. Only the non-`DISTINCT`
/// `count`/`sum`/`avg`/`min`/`max` kinds are admissible, and any other
/// kind declines the whole batch.
#[cfg_attr(not(feature = "vortex-store"), allow(dead_code))]
#[derive(Debug, Clone, Copy)]
pub(crate) struct PushedAgg {
    pub kind: AggregateKind,
    pub operand: PushedOperand,
}

/// One pushed fold's request: the answered timestamp, the batch's ids, the
/// selection mask over them, the optional compiled predicate with its
/// resolved row-invariant bounds, the caller's grouping, the aggregates to
/// land, and — beside a [`PushedOperand::KeyCount`] aggregate — the rows'
/// residual key counts. The answer goes to the sink beside it
/// ([`PropStore::fold`]).
#[cfg_attr(not(feature = "vortex-store"), allow(dead_code))]
#[derive(Clone, Copy)]
pub(crate) struct FoldRequest<'a> {
    pub ts: u64,
    pub ids: &'a [NodeId],
    pub mask: &'a [u64],
    pub pred: Option<(&'a NodeBytecode, &'a [Value])>,
    pub key: GroupKeySource<'a>,
    pub aggs: &'a [PushedAgg],
    /// Each row's property keys the store does not carry, aligned to `ids`
    /// — the compact residual record's count the executor reads under one
    /// guard (the store never reads a compact record). Required beside a
    /// [`PushedOperand::KeyCount`] aggregate, absent otherwise.
    pub residual_keys: Option<&'a [u32]>,
}

/// One pushed fold's answer for one group's rows: the column arithmetic a
/// tier computed for an accumulator seat. A count and an exact integer sum
/// are built from the encoded column, never a per-row [`Value`]; an
/// extremum carries the group's one surviving value.
#[cfg_attr(not(feature = "vortex-store"), allow(dead_code))]
#[derive(Debug, Clone)]
pub(crate) enum PushedFold {
    Count(u64),
    /// An all-integer operand group: the exact sum and the non-null value
    /// count (`avg` divides the sum, `sum` answers it).
    ExactSum {
        sum: i64,
        n: u64,
    },
    /// A group's extremum; `min = true` for `min` of the operand column.
    Extreme {
        min: bool,
        value: Value,
    },
}

/// One carried-column fold's answers: each distinct key cell with its
/// aggregate partials aligned to the request's aggregates (`None` where the
/// fold has nothing to land — an all-null extremum or sum).
#[cfg_attr(not(feature = "vortex-store"), allow(dead_code))]
pub(crate) type PushedKeyedAnswers = Vec<(Value, Vec<Option<PushedFold>>)>;

/// The property-read contract the executor's read boundary dispatches to.
pub(crate) trait PropStore: Send + Sync + std::fmt::Debug {
    /// Batched row read: for each id, the values of `kids` in order
    /// (`None` = absent/null). `served = false` marks a row the tier does
    /// not serve at `ts`; the caller falls back to the compact record for
    /// it. `Err` is a decode failure and travels to the statement.
    fn read_rows(&self, ts: u64, ids: &[NodeId], kids: &[PropKeyId]) -> Result<Vec<RowRead>>;

    /// Typed columns for a batch, one per kid — `Ok(None)` when the tier
    /// cannot answer the whole batch (a residual key, a row it does not
    /// serve), and the caller runs its decoded path.
    fn columns(&self, ts: u64, ids: &[NodeId], kids: &[PropKeyId]) -> Result<Option<Vec<Column>>>;

    /// One typed column for the batch — the scan-projection, ORDER BY and
    /// DISTINCT single-key case. `Ok(None)` declines as [`Self::columns`].
    fn slice(&self, ts: u64, ids: &[NodeId], kid: PropKeyId) -> Result<Option<Column>>;

    /// The nodes' label-id list per row — the input to a `labels(n)`
    /// grouping key. `Ok(None)` declines as [`Self::columns`].
    #[allow(dead_code)]
    fn labels(&self, ts: u64, ids: &[NodeId]) -> Result<Option<Column>>;

    /// Evaluate the compiled predicate over `ids`, clearing the mask bits
    /// that fail (Cypher 3VL). `consts` holds every row-invariant bound the
    /// program reads, in the program's const order — the executor resolves
    /// them, so the tier never evaluates an expression. `Ok(true)` = the tier
    /// answered the whole batch; `Ok(false)` = decline, and the caller runs
    /// the row evaluator. `Err` is a decode failure.
    fn filter(
        &self,
        ts: u64,
        ids: &[NodeId],
        pred: &NodeBytecode,
        consts: &[Value],
        mask: &mut SelectionMask,
    ) -> Result<bool>;

    /// Fold `req.aggs` per group of the caller-supplied `req.key` over the
    /// masked rows of `req.ids` under `req.pred` at `req.ts`, landing into
    /// `sink`'s accumulators. `req.pred` is the compiled predicate and its
    /// resolved row-invariant bounds — a count then answers the group from
    /// its zone map and its encoded mask, never a row materialization.
    /// `Ok(true)` = the tier answered the whole batch; `Ok(false)` =
    /// decline, and the caller runs its decoded fold. `Err` is a decode
    /// failure.
    #[allow(dead_code)]
    fn fold(&self, req: FoldRequest<'_>, sink: &mut TableStorage) -> Result<bool>;

    /// [`Self::fold`] for a [`GroupKeySource::Column`] request: the tier
    /// groups the masked rows of `req.ids` by `key`'s encoded column per
    /// row group and answers, per distinct cell, that cell's aggregate
    /// partials — no per-row key materialization and no per-row store read.
    /// The caller maps each answered cell to its Cypher group key and lands
    /// the partials through its accumulators' own arithmetic. `Ok(None)` =
    /// decline (the request does not name a column key, or the shape is
    /// outside the column arithmetic), and the caller runs its decoded
    /// fold; `Err` is a decode failure. The answer is bounded by the
    /// batch's distinct cells, never the statement's key cardinality.
    #[allow(dead_code)]
    fn fold_keyed_column(&self, _req: FoldRequest<'_>) -> Result<Option<PushedKeyedAnswers>> {
        Ok(None)
    }

    /// `=` / `IN` rows over the store's column for `kid`, capped at
    /// `cap + 1`, **ascending and deduplicated** — the shape the engine's
    /// candidate merge consumes (a two-pointer union with no duplicate
    /// guard and no closing re-sort, LABS-803), so an answer in row order
    /// or with repeats is not a slow answer but a corrupting one. The
    /// caller narrows the answer to its pattern labels (the seam's
    /// `prop_store_equality`), so the tier answers the column alone.
    /// `None` leaves the lookup to the index route.
    fn equality(
        &self,
        _kid: PropKeyId,
        _values: &[Value],
        _cap: Option<usize>,
    ) -> Result<Option<Vec<NodeId>>> {
        Ok(None)
    }

    /// The extremum/count folds over one column — the aggregate shapes
    /// ADR-0611's ladder recognizes. The answer aligns position-wise with
    /// `wants`, one entry per ask; `None` for the whole call — a fold
    /// that cannot be answered included — leaves the shape to the
    /// postings path and the scan.
    fn folds(
        &self,
        _labels: &[LabelId],
        _kid: PropKeyId,
        _wants: &[PropFold],
    ) -> Result<Option<Vec<Value>>> {
        Ok(None)
    }

    /// One `(value, count)` pair per distinct non-null value of `kid`
    /// over the rows carrying `labels` — the shape ADR-0611's grouped
    /// rung folds into its charged table. The absent-value group is the
    /// engine's own (`null_group` reads the label's live count in the
    /// exactness window) — the store never carries it. `None` the shape
    /// to the postings path and the scan.
    fn grouped_counts(
        &self,
        _labels: &[LabelId],
        _kid: PropKeyId,
    ) -> Result<Option<Vec<(Value, u64)>>> {
        Ok(None)
    }

    /// Whether the store carries a column for interned key `kid`. A store
    /// that promotes only some types answers the keys it carries.
    /// Required, with no permissive default: a store that forgot to
    /// declare it would answer `read_rows` for a key it has no column
    /// for, reporting null where the compact records hold the value.
    fn carries(&self, kid: PropKeyId) -> bool;

    /// Whether the store answers reads at `ts`; a store built from one
    /// snapshot declines every other timestamp, and the compact records
    /// answer. Required for the same reason as [`Self::carries`].
    fn serves_at(&self, ts: u64) -> bool;

    /// Every carried key the tier holds, as interned key ids.
    fn keys(&self) -> Vec<PropKeyId>;

    /// The publication feed (ADR-0665's versioning step 1): every row a
    /// commit changed arrives here once, inside the publication's write
    /// window and BEFORE the commit's ts becomes visible to readers
    /// (`end_write` feeds the store, then stores `published_ts`) — a
    /// reader that resolves the new ts must find the delta already
    /// holding the publication, never the pre-commit columns. A store that keeps a delta overlay appends these as its
    /// versioned entries; one that serves a single immutable snapshot
    /// (the round-1/3 shape) can decline future reads instead, with an
    /// empty arm stating that choice. Required, with no permissive
    /// default, for the same reason as [`Self::carries`]: a store that
    /// forgot to declare its feed policy would silently drop every
    /// publication. `ts` is monotonic across calls; an aborted write
    /// never reaches here.
    fn on_publication(&self, ts: u64, rows: &[PublishedRow]);

    /// What the ADR-0042 counter charges for the store: compressed
    /// blocks, decoded caches and the delta.
    #[allow(dead_code)]
    fn retained_bytes(&self) -> u64;

    /// Take the retained-bytes change since the last drain, so a read's
    /// cache growth is charged exactly once (batched, never per point).
    /// A store whose retained bytes have not moved since the last drain
    /// answers `0` without touching its sums (the drain's dirty gate).
    #[allow(dead_code)]
    fn take_pending_charge(&self) -> i64;

    /// The store's PROFILE engagement counters (ADR-1065): the pushed
    /// predicate's and fold's answered batches, the zone-map pruned groups
    /// and the decoded group columns. The tier counts on its own atomics,
    /// so a store that does not push (the compact records) keeps the
    /// default — all zeros, never a fabricated count.
    #[allow(dead_code)]
    fn pushdown_counters(&self) -> crate::metrics::StorePushdownCounters {
        crate::metrics::StorePushdownCounters::default()
    }

    /// Point read: the value of `kid` on `id`, visible at `ts`. A
    /// provided batch of one — every store answers one implementation.
    /// A row the tier does not serve reads as an absence.
    fn point(&self, ts: u64, id: NodeId, kid: PropKeyId) -> Result<Option<Value>> {
        let mut rows = self.read_rows(ts, std::slice::from_ref(&id), std::slice::from_ref(&kid))?;
        Ok(match rows.pop() {
            Some(RowRead {
                served: true,
                mut values,
            }) => values.pop().flatten(),
            _ => None,
        })
    }

    /// Whole-node read: for each id the carried-key property map built
    /// straight from the tier's typed columns, `None` for a row the tier does
    /// not serve. `Ok(None)` declines the whole batch, and the caller merges
    /// the compact records with [`Self::read_rows`] instead (the delta path).
    /// The carried keys and their interned names are the store's own,
    /// resolved once at load — never a per-batch `keys()` rebuild.
    fn node_maps(&self, _ts: u64, _ids: &[NodeId]) -> Result<Option<Vec<Option<PropertyMap>>>> {
        Ok(None)
    }
}

/// One changed row a publication hands the attached store — the
/// delta-overlay feed (ADR-0665's versioning step 1): the row's committed
/// state at the publication's `ts`. `props` is the row's FULL property
/// state by interned key (a key the store carries that is absent here is
/// absent at `ts` — the row state, not a patch); `labels` are the interned
/// label ids it carries; `deleted` is the tombstone for a row the commit
/// removed.
// The fields are read by a columnar store's publication feed; the
// default compact store drains the pending set without reading them.
#[cfg_attr(not(feature = "vortex-store"), allow(dead_code))]
pub struct PublishedRow {
    pub id: NodeId,
    /// The row's label ids — carried for a store that serves label arms.
    #[allow(dead_code)]
    pub labels: Vec<LabelId>,
    pub props: Vec<(PropKeyId, Value)>,
    pub deleted: bool,
}

/// The attached experimental store's whole state (ADR-0665 A/B) — the
/// shared cell, the publication feed's pending rows, and the
/// write-lifecycle hooks that keep them — one bundle beside its contract
/// in this module, so the graph's central state file carries one field.
#[derive(Debug, Default)]
pub(crate) struct AttachedStore {
    /// The installed store; empty until [`Self::attach`] publishes one.
    cell: OnceLock<Arc<dyn PropStore>>,
    /// Rows a write window marked for the store's publication feed
    /// (ADR-0665 versioning step 1) — taken and handed to the store at
    /// the commit's publication close, cleared on abort. Beside the
    /// checkpoint's own dirty sets, not part of them: the checkpoint's
    /// take-and-clear must never starve the feed.
    pending: std::sync::Mutex<std::collections::HashSet<NodeId>>,
}

impl AttachedStore {
    /// Install a store: first attach wins, a second call leaves the
    /// published store untouched, drops the argument, and returns
    /// `false`. The graph must be quiescent — the store is built from
    /// its state at attach time.
    #[allow(dead_code)]
    pub(crate) fn attach(&self, store: Arc<dyn PropStore>) -> bool {
        self.cell.set(store).is_ok()
    }

    /// The installed store, if any.
    pub(crate) fn get(&self) -> Option<&Arc<dyn PropStore>> {
        self.cell.get()
    }

    /// Mark `id` for the publication feed — gated on a store being
    /// attached, so the default write path pays one acquire load, not a
    /// second mutex for a set nobody drains.
    pub(crate) fn mark_dirty(&self, id: NodeId) {
        if self.cell.get().is_some() {
            self.pending.lock().unwrap().insert(id);
        }
    }

    /// The write window's marked rows, taken: the commit's publication
    /// close materializes and hands them to the store.
    pub(crate) fn take_pending(&self) -> Vec<NodeId> {
        std::mem::take(&mut *self.pending.lock().unwrap())
            .into_iter()
            .collect()
    }

    /// An aborted write never reaches the feed.
    pub(crate) fn clear(&self) {
        self.pending.lock().unwrap().clear();
    }
}

impl Graph {
    /// Install an experimental property store (ADR-0665 A/B): point reads
    /// and the equality/aggregate lookups then route to it.
    #[allow(dead_code)]
    pub(crate) fn attach_prop_store(&self, store: Arc<dyn PropStore>) -> bool {
        self.attached_store.attach(store)
    }

    /// The interned id of `name`, if a property or label of that name has
    /// been interned. The A/B harnesses and the store's loader seams map their
    /// name-keyed lookups through this boundary.
    #[doc(hidden)]
    pub fn interned_id(&self, name: &str) -> Option<PropKeyId> {
        self.interner.key_id(name)
    }

    /// Whether a store is attached — the CLI's experimental store-info note
    /// reads this without reaching the store.
    pub fn has_attached_prop_store(&self) -> bool {
        self.attached_prop_store().is_some()
    }

    /// The store attached to this graph, if any.
    pub(crate) fn attached_prop_store(&self) -> Option<&Arc<dyn PropStore>> {
        self.attached_store.get()
    }

    /// The attached store when it answers reads at `ts` — the one
    /// attached-store gate every read shape consults.
    pub(crate) fn serving_store(&self, ts: u64) -> Option<&Arc<dyn PropStore>> {
        self.attached_prop_store()
            .filter(|store| store.serves_at(ts))
    }

    /// [`Self::serving_store`] as an owned handle — the per-statement
    /// resolution's one-time call (ADR-0665 A/B): a statement's read guard
    /// pins the publication epoch, so this answer cannot move while the
    /// statement runs (ADR-0508's placement argument), and every read
    /// below the overlay dispatches through the one handle instead of
    /// re-resolving per read.
    pub(crate) fn serving_store_handle(&self, ts: u64) -> Option<Arc<dyn PropStore>> {
        self.serving_store(ts).cloned()
    }

    /// The attached store's PROFILE engagement counters (ADR-1065), all
    /// zeros when no store is attached — the clause tick's snapshot reads
    /// them here, so a store the statement declined contributes nothing.
    pub(crate) fn store_pushdown_counters(&self) -> crate::metrics::StorePushdownCounters {
        self.attached_prop_store()
            .map_or_else(Default::default, |store| store.pushdown_counters())
    }

    /// Whether the store preempts a cold lazy pair: a consult on a pair
    /// whose postings are not yet built, with a serving store attached.
    pub(in crate::graph) fn store_preempts_cold_pair(
        &self,
        consult: StoreConsult,
        pair: (LabelId, PropKeyId),
        ts: u64,
    ) -> bool {
        consult == StoreConsult::Consult
            && !self.prop_pair_built(pair)
            && self.serving_store(ts).is_some()
    }

    /// The store's `=` / `IN` arm for the executor's equality serves. `cap`
    /// is the capped serve's stop (`cap + 1`); `None` answers in full. `None`
    /// leaves the lookup to the index route.
    pub(crate) fn prop_store_equality(
        &self,
        labels: &[String],
        key: &str,
        values: &[Value],
        ts: u64,
        cap: Option<usize>,
    ) -> Option<Vec<NodeId>> {
        let store = self.serving_store(ts)?;
        let (kid, lids) = self.resolved_serving(store, labels, key)?;
        // A decode failure declines this lookup arm to the index route and
        // the scan, whose point reads run through the fallible seam and
        // surface it; the arm itself has no statement to report to.
        let ids = store.equality(kid, values, cap).ok()??;
        // A capped answer longer than `cap` means the tier stopped early:
        // the seek is incomplete, and that verdict must survive the label
        // narrowing (a narrowed answer of at most `cap` ids would otherwise
        // read as complete while later label matches may exist).
        let over_cap = cap.is_some_and(|cap| ids.len() > cap);
        // The tier answers the column alone; the label requirement is the
        // seam's, narrowed through the same per-id label probe the label
        // scan's own route reads.
        let ids: Vec<NodeId> = if lids.is_empty() {
            ids
        } else {
            ids.into_iter()
                .filter(|&id| {
                    lids.iter()
                        .all(|&lid| self.node_carries_label_at(id, lid, ts))
                })
                .collect()
        };
        if over_cap && cap.is_some_and(|cap| ids.len() <= cap) {
            return None;
        }
        // The store answer's acceptance protocol (the folds alignment
        // and `null_group`'s checked subtraction are the siblings): the
        // engine's candidate merge is a two-pointer union over ascending,
        // deduplicated sides, so an out-of-crate answer that is unsorted
        // or repeats ids would silently corrupt the merge — decline to
        // the index route, the one answer to a broken store.
        let ascending_dedup = ids.windows(2).all(|pair| pair[0] < pair[1]);
        ascending_dedup.then_some(ids)
    }

    /// The store's aggregate arm for ADR-0611's ladder — the folds rung.
    /// Serves behind the declared postings (the caller checks), gated by
    /// the same attach/snapshot/carry rules as the set arms; `None`
    /// leaves the shape to the postings path and the scan.
    pub(crate) fn prop_store_folds(
        &self,
        labels: &[String],
        key: &str,
        wants: &[PropFold],
        ts: u64,
    ) -> Result<Option<Vec<Value>>> {
        let Some(store) = self.serving_store(ts) else {
            return Ok(None);
        };
        let Some((kid, lids)) = self.resolved_serving(store, labels, key) else {
            return Ok(None);
        };
        // The store answer's ONE acceptance protocol, owned at the seam:
        // the answer aligns position-wise with `wants`, one entry per
        // ask — a store answering any other length is broken and the
        // whole arm declines to the postings path, never a partial row
        // (the ladder's rungs consume validated answers only; the
        // grouped arm's twin guard is `null_group`'s checked
        // subtraction, which declines a broken count the same way).
        let Some(served) = store.folds(&lids, kid, wants)? else {
            return Ok(None);
        };
        Ok((served.len() == wants.len()).then_some(served))
    }

    /// The store's aggregate arm for ADR-0611's ladder — the grouped
    /// rung's feed. Same gates; `None` leaves it to the postings path.
    pub(crate) fn prop_store_grouped_counts(
        &self,
        labels: &[String],
        key: &str,
        ts: u64,
    ) -> Result<Option<Vec<(Value, u64)>>> {
        let Some(store) = self.serving_store(ts) else {
            return Ok(None);
        };
        let Some((kid, lids)) = self.resolved_serving(store, labels, key) else {
            return Ok(None);
        };
        store.grouped_counts(&lids, kid)
    }

    /// Hand the attached store the rows this commit changed — the
    /// delta-overlay feed (ADR-0665's versioning step 1). Runs inside the
    /// publication close, after `commit_ts` advanced and before the write
    /// window ends: every pending row's committed state materializes once
    /// (labels by id, properties by id from the compact record), the
    /// tombstone for a row the commit removed. A store with a delta
    /// overlay appends these as its versioned entries; the round-1/3
    /// single-snapshot stores ignore them with an empty arm. Aborted
    /// writes never reach here — `abort_write` clears the pending set
    /// without publishing.
    pub(in crate::graph) fn publish_to_prop_store(&self, ts: u64) {
        let ids = self.attached_store.take_pending();
        let Some(store) = self.attached_prop_store() else {
            // Nothing is attached: the pending set drained above, so a
            // later attach never receives a stale backlog.
            return;
        };
        if ids.is_empty() {
            return;
        }
        let mut rows = Vec::with_capacity(ids.len());
        for id in ids {
            let vers = self.nodes.get(&id);
            match vers.as_ref().and_then(|vers| visible_version(vers, ts)) {
                Some(v) => rows.push(PublishedRow {
                    id,
                    labels: v.live.label_ids(&self.interner).to_vec(),
                    props: v
                        .live
                        .props
                        .iter()
                        .map(|(kid, value)| (kid, value.to_owned()))
                        .collect(),
                    deleted: false,
                }),
                None => rows.push(PublishedRow {
                    id,
                    labels: Vec::new(),
                    props: Vec::new(),
                    deleted: true,
                }),
            }
        }
        store.on_publication(ts, &rows);
    }

    /// The one carry/label gate every key-shaped store arm consults: the
    /// interned id of `key` the store carries, and the interned label ids.
    /// `None` — the key or a label was never interned, or the store carries
    /// no column for the key — leaves the read to the index route, the
    /// postings path and the scan.
    fn resolved_serving(
        &self,
        store: &Arc<dyn PropStore>,
        labels: &[String],
        key: &str,
    ) -> Option<(PropKeyId, Vec<LabelId>)> {
        // A key no node carries, or one whose values the store does not
        // promote, falls through: a promoted column answers every value.
        let kid = self.interned_id(key)?;
        if !store.carries(kid) {
            return None;
        }
        let lids = self.interned_labels(labels)?;
        Some((kid, lids))
    }

    /// The interned ids of every label, or `None` when one was never
    /// interned (no node carries it, so the answer is empty).
    fn interned_labels(&self, labels: &[String]) -> Option<Vec<LabelId>> {
        labels.iter().map(|label| self.label_id(label)).collect()
    }
}
