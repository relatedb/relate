//! The Vortex row-group property store (ADR-1065), behind the default-off
//! `vortex-store` gate (ADR-0703): one [`ColumnSource`] per open, built at
//! restore from the parquet-wide node parts' decoded Arrow batches, whose
//! decoded row groups and zone maps feed every property-read shape through
//! the executor's [`PropStore`](super::prop_store::PropStore) seam.
//!
//! The loader builds the store directly from the checkpoint shards
//! (ADR-1065 point 2): the Parquet reader hands this module one part's
//! batches at a time, each sealed into a Vortex table, so the promoted
//! columns never pass through `Node` or `PropertyMap` values. The compact
//! The compact records are residual — the loader strips the promoted keys
//! from them ([`Graph::load_checkpoint_nodes_residual`](super::Graph)) — so
//! the store is the one copy of a promoted key. It claims only the keys it
//! answers for every row it serves ([`ColumnSource::shared_key_names`]) and
//! serves every timestamp at or after the checkpoint's own: the base snapshot
//! is immutable, so an unchanged row reads the same at any later timestamp,
//! and a row a commit changed resolves through the write-side delta overlay
//! ([`VortexStore::on_publication`]) fed by the publication close. A read
//! below the snapshot, a key it does not carry, and a row outside its parts
//! fall to the compact record.
//!
//! The pushed node predicate answers through [`filter`](VortexStore::filter_batch):
//! the compiled program over the decoded typed group columns, with each row
//! group's zone map pruning it before any decode. The pushed aggregate
//! [`fold`](VortexStore::fold) answers the executor-supplied grouping from
//! the same row-group statistics and encoded columns
//! ([`fold`](self::fold)); a shape it does not answer declines to the
//! executor's decoded fold.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

#[cfg(feature = "test-hooks")]
use relate_core::atomic64::AtomicU64;
use relate_core::{Error, NodeId, PropertyMap, Result, Value};
use relate_names::PropKeyId;

use arrow::record_batch::RecordBatch;

use super::prop_store::{PropStore, PublishedRow, RowRead};
use super::Graph;
use crate::eval::bytecode::{
    equality_mask, equality_verdict, NodeBytecode, SelectionMask, ZoneAnswer,
};
use crate::exec::chunk::Column;
use crate::exec::TableStorage;

mod column_source;
pub(crate) mod compat;
use column_source::ColumnSource;
mod columns;
mod ctx;
use ctx::ReadCtx;
mod filter;
mod fold;
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub use fold::{take_keyed_buckets_max, take_keyed_fold_ids_max};
mod row_group;

use row_group::RowGroupTable;

/// One row's store read as the loader seams report it: the served flag and
/// the values in the requested key order.
pub type StoreRowRead = (bool, Vec<Option<Value>>);

/// The store-side read counters: block reader cache hits, misses and
/// evictions, chunk decodes, and property cells decoded — single cells a
/// point read indexes out of a cursor-held column, or the requested cells a
/// batch read takes out of a touched group's chunk. Read by the A/B harness
/// and the profiler to attribute a read's cost; a batch's `decoded_cells`
/// against its `chunk_decodes` is the bound on how much a read materializes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VortexStoreCounters {
    pub leaf_hits: u64,
    pub leaf_misses: u64,
    pub leaf_evictions: u64,
    pub chunk_decodes: u64,
    pub cursor_cells: u64,
    pub decoded_cells: u64,
}

/// One row group per this many rows in the loader-sealed parts (ADR-1065
/// point 1), the measurement's `G`: pruning stays at row-group granularity
/// while the file grows only 2.5% beside the default writer's blocks.
const COLUMN_GROUP_ROWS: usize = 8192;

/// The row-group size the loader seals with: [`COLUMN_GROUP_ROWS`], or the
/// test override a dependent crate's tests set (`test-hooks`) so a test can
/// seal many small groups without staging 8192 rows each.
fn column_group_rows() -> usize {
    #[cfg(feature = "test-hooks")]
    if let Some(rows) = TEST_COLUMN_GROUP_ROWS.with(std::cell::Cell::get) {
        return rows;
    }
    COLUMN_GROUP_ROWS
}

#[cfg(feature = "test-hooks")]
thread_local! {
    static TEST_COLUMN_GROUP_ROWS: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

/// Run `f` with the loader sealing row groups of `rows` rows — the
/// `test-hooks` seam for a dependent crate's tests (`cfg(test)` items do not
/// exist across a crate boundary).
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn with_column_group_rows<T>(rows: usize, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<usize>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_COLUMN_GROUP_ROWS.with(|cell| cell.set(self.0));
        }
    }
    let _restore = Restore(TEST_COLUMN_GROUP_ROWS.with(|cell| cell.replace(Some(rows))));
    f()
}

/// The decoded-group cache's byte budget (ADR-1065 point 9): one shared limit
/// every decoded cache draws from, so a read never holds a whole column, the
/// caches' summed resident bytes never pass the limit, and the retained bytes
/// are charged. Sized for a handful of decoded groups.
const COLUMN_DECODE_CACHE_BUDGET: u64 = 1 << 23;

/// Whether the decoded caches share one budget — the ADR-1010 off switch.
/// True in every shipped build; the `test-hooks` setter below flips it to
/// restore the prior independent-cache behaviour for a differential run.
#[cfg(feature = "test-hooks")]
static SHARED_DECODE_BUDGET: AtomicBool = AtomicBool::new(true);

/// Whether the decoded caches share one budget (the default) or each carry the
/// whole limit (the ADR-1010 off switch).
#[cfg(feature = "test-hooks")]
pub(super) fn shared_decode_budget() -> bool {
    SHARED_DECODE_BUDGET.load(Ordering::Relaxed)
}

/// Flip the decoded-cache budget mode — the ADR-1010 switch that restores the
/// prior independent-cache behaviour (each cache bounded by the whole limit)
/// so a differential run compares the two budget modes' answers.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn set_shared_decode_budget(shared: bool) {
    SHARED_DECODE_BUDGET.store(shared, Ordering::Relaxed);
}

/// The store's point-read count since the last take — the `test-hooks` seam
/// that pins a batch projection to the store's batch path (zero point reads
/// when the slice/gather answers a whole batch).
#[cfg(feature = "test-hooks")]
static POINT_READS: AtomicU64 = AtomicU64::new(0);

/// The ascending point cursor's hit count since the last take — the
/// `test-hooks` seam proving a per-row property read was answered from the
/// decoded typed group column, never a leaf decode.
#[cfg(feature = "test-hooks")]
static CURSOR_HITS: AtomicU64 = AtomicU64::new(0);

/// Note one point read answered by the ascending cursor.
#[cfg(feature = "test-hooks")]
pub(in crate::graph) fn note_cursor_hit() {
    CURSOR_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Take the store's point-read count, resetting it — the `test-hooks` reader.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn take_point_reads() -> u64 {
    POINT_READS.swap(0, std::sync::atomic::Ordering::Relaxed)
}

/// Take the ascending point cursor's hit count, resetting it — the
/// `test-hooks` reader.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn take_cursor_hits() -> u64 {
    CURSOR_HITS.swap(0, std::sync::atomic::Ordering::Relaxed)
}

/// The pushed aggregate folds the store answered since the last take — the
/// `test-hooks` seam proving a grouped aggregate reached the store's fold.
#[cfg(feature = "test-hooks")]
static STORE_FOLDS: AtomicU64 = AtomicU64::new(0);

/// The distinct threads that answered a pushed fold since the last take — the
/// `test-hooks` seam proving the fold ran on more than one parallel worker,
/// not merely that it ran.
#[cfg(feature = "test-hooks")]
static STORE_FOLD_THREADS: std::sync::Mutex<
    Option<std::collections::HashSet<std::thread::ThreadId>>,
> = std::sync::Mutex::new(None);

/// Note one answered pushed fold.
#[cfg(feature = "test-hooks")]
fn note_store_fold() {
    STORE_FOLDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    STORE_FOLD_THREADS
        .lock()
        .expect("the store-fold thread set is never held across a panic")
        .get_or_insert_with(std::collections::HashSet::new)
        .insert(std::thread::current().id());
}

/// Take the answered pushed-fold count, resetting it — the `test-hooks`
/// reader.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn take_store_folds() -> u64 {
    STORE_FOLDS.swap(0, std::sync::atomic::Ordering::Relaxed)
}

/// Take the count of distinct threads that answered a pushed fold, resetting
/// it — the `test-hooks` reader: two or more proves the fold parallelized.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn take_store_fold_threads() -> u64 {
    STORE_FOLD_THREADS
        .lock()
        .expect("the store-fold thread set is never held across a panic")
        .take()
        .map_or(0, |threads| {
            u64::try_from(threads.len()).unwrap_or(u64::MAX)
        })
}

/// The keys the store answers for every row it serves: their interned ids and
/// precomputed names behind one shared slice, so a whole-node batch clones the
/// `Arc`, never the list.
type CarriedKeys = RwLock<Arc<Vec<(u32, Arc<str>)>>>;

/// The row-group store as the engine's [`PropStore`]: the column source plus
/// the interned key ids the kid-keyed seam needs. The source owns the parts,
/// their row groups and their decoded caches; this wrapper translates key ids,
/// holds the source behind an `Arc` the graph can share, and keeps the write
/// delta overlay.
pub(crate) struct VortexStore {
    source: Arc<ColumnSource>,
    /// `(kid, name)` per promoted key the source carries, in first-seen
    /// order. Every stored column's name is interned at load, so a source key
    /// always has its id. Read once per staged part to map names to ids.
    key_ids: RwLock<Vec<(u32, Arc<str>)>>,
    /// The kid-to-name map, built beside [`Self::key_ids`]: a point read's
    /// name lookup is one hash probe, never a linear scan of the id list.
    /// Immutable after the loader's last part.
    names: RwLock<HashMap<u32, Arc<str>>>,
    /// The keys the store answers for every row it serves — the source's
    /// shared key names, mapped to their ids on every staged part, with the
    /// names precomputed once at load so a whole-node batch never rebuilds
    /// them. Immutable after the loader's last part.
    shared_keys: CarriedKeys,
    /// The write-side delta overlay (ADR-0665 round 5 step 1): per changed
    /// row, the committed versions a publication appended, newest last, each
    /// carrying the row's full carried-key state or its tombstone. An
    /// unchanged row never appears here and reads the base snapshot.
    delta: RwLock<HashMap<NodeId, Vec<DeltaRow>>>,
    /// Whether the delta overlay holds any row — an atomic gate so a read on
    /// an unchanged store never takes the overlay's write lock.
    delta_present: AtomicBool,
}

/// One committed version of a changed row in the delta overlay: the commit
/// timestamp it landed at, its carried-key cells in `shared` key order (an
/// absent key is `None` — the row state, not a patch), and the tombstone for
/// a row the commit removed.
struct DeltaRow {
    ts: u64,
    cells: Vec<(u32, Option<Value>)>,
    deleted: bool,
}

impl std::fmt::Debug for VortexStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VortexStore")
            .field("column_source", &self.source)
            .finish_non_exhaustive()
    }
}

impl VortexStore {
    /// A store answering from the snapshot stamped `base_ts`, with no part
    /// staged yet.
    fn new(base_ts: u64) -> VortexStore {
        VortexStore {
            source: Arc::new(ColumnSource::new(
                Vec::new(),
                COLUMN_DECODE_CACHE_BUDGET,
                base_ts,
            )),
            key_ids: RwLock::new(Vec::new()),
            names: RwLock::new(HashMap::new()),
            shared_keys: RwLock::new(Arc::new(Vec::new())),
            delta: RwLock::new(HashMap::new()),
            delta_present: AtomicBool::new(false),
        }
    }

    /// The interned id `kid` names, when the source carries the key — one
    /// hash probe over the map built at load.
    fn name(&self, kid: PropKeyId) -> Option<Arc<str>> {
        self.names.read().unwrap().get(&kid.raw()).cloned()
    }

    /// The interned id this store carries `name` under, when it carries it —
    /// the compiled predicate's key-name lookup.
    fn key_id(&self, name: &str) -> Option<u32> {
        self.key_ids
            .read()
            .unwrap()
            .iter()
            .find(|(_, known)| &**known == name)
            .map(|(kid, _)| *kid)
    }

    /// Append one staged part, interning every key it carries and re-reading
    /// the keys every part shares.
    fn push_part(&self, table: RowGroupTable, mut intern: impl FnMut(&str) -> u32) {
        {
            let mut key_ids = self.key_ids.write().unwrap();
            let mut names = self.names.write().unwrap();
            for name in table.column_names() {
                if key_ids.iter().any(|(_, known)| &**known == name) {
                    continue;
                }
                let kid = intern(name);
                let name: Arc<str> = Arc::from(name);
                key_ids.push((kid, Arc::clone(&name)));
                names.insert(kid, name);
            }
        }
        self.source.push_table(table);
        let shared_keys: Vec<(u32, Arc<str>)> = {
            let key_ids = self.key_ids.read().unwrap();
            self.source
                .shared_key_names()
                .iter()
                .filter_map(|name| {
                    key_ids
                        .iter()
                        .find(|(_, known)| known == name)
                        .map(|(kid, arc)| (*kid, Arc::clone(arc)))
                })
                .collect()
        };
        *self.shared_keys.write().unwrap() = Arc::new(shared_keys);
    }

    /// How many shard parts the loader staged.
    fn parts(&self) -> usize {
        self.source.parts()
    }

    /// The store-side read counters at this instant.
    fn counters(&self) -> VortexStoreCounters {
        self.source.counters()
    }

    /// The store's retained bytes as `(compressed file chunks, decoded
    /// caches)` — the memory-bound test's split, so the decoded total is
    /// compared with the one shared budget.
    fn structure_split(&self) -> (u64, u64) {
        self.source.structure_split()
    }

    /// The one byte limit the decoded caches share (ADR-1065 point 9).
    fn decode_budget(&self) -> u64 {
        self.source.decode_budget()
    }

    /// The delta overlay's retained bytes: each version's own record plus its
    /// carried cells. An approximation — the overlay is prototype-scale until
    /// the seal folds it into a rewritten shard (ADR-0665 round 5).
    fn delta_bytes(&self) -> u64 {
        let delta = self.delta.read().unwrap();
        let per_cell = std::mem::size_of::<(u32, Option<Value>)>() as u64;
        delta
            .values()
            .flat_map(|versions| versions.iter())
            .map(|version| {
                std::mem::size_of::<DeltaRow>() as u64 + version.cells.len() as u64 * per_cell
            })
            .sum()
    }

    /// One typed column for `ids` from `kid`'s decoded groups, or `None` when
    /// the store does not carry the key or a touched part holds it residual.
    fn column_for(
        &self,
        ids: &[NodeId],
        kid: PropKeyId,
        read: &mut ReadCtx,
    ) -> Result<Option<Column>> {
        let Some(name) = self.carried_name(kid) else {
            return Ok(None);
        };
        self.source.chunk_column(ids, kid.raw(), &name, read)
    }

    /// One values-only typed column for `ids` from `kid`'s requested cells —
    /// the aggregate and row-fill shape, bounded by the ids.
    fn values_for(
        &self,
        ids: &[NodeId],
        kid: PropKeyId,
        read: &mut ReadCtx,
    ) -> Result<Option<Column>> {
        let Some(name) = self.carried_name(kid) else {
            return Ok(None);
        };
        self.source.chunk_values(ids, kid.raw(), &name, read)
    }

    /// `kid`'s column name when the store carries the key — the one gate both
    /// batch column shapes resolve a read through.
    fn carried_name(&self, kid: PropKeyId) -> Option<Arc<str>> {
        self.carries(kid).then(|| self.name(kid)).flatten()
    }

    /// Whether a write publication has landed a delta, which the columnar
    /// paths cannot merge: they decline and the executor's decoded path, which
    /// reads through [`Self::read_rows`], answers the rows.
    fn has_delta(&self) -> bool {
        self.delta_present.load(Ordering::Acquire)
    }
}

impl PropStore for VortexStore {
    // The lean single-id read: a point that answers from the typed cache (or
    // the cold block reader) directly, never the batch machinery's per-call
    // `Vec`s. A per-row `eval::prop` across a scan (`RETURN n.key`, an
    // `ORDER BY`/`DISTINCT` key, an expand's `RETURN m.key`) pays this instead
    // of a one-row `read_rows`. The delta overlay resolves first, exactly as
    // the batch path does.
    fn point(&self, ts: u64, id: NodeId, kid: PropKeyId) -> Result<Option<Value>> {
        #[cfg(feature = "test-hooks")]
        POINT_READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // The carry gate is the caller's (`point_through`, `node_prop_batch`
        // and the overlay reads all check `carries` before a point), so the
        // point does not re-ask it; the snapshot gate stays here.
        if !self.serves_at(ts) {
            return Ok(None);
        }
        if self.delta_present.load(Ordering::Acquire) {
            if let Some(version) = self
                .delta
                .read()
                .unwrap()
                .get(&id)
                .and_then(|versions| versions.iter().rev().find(|version| version.ts <= ts))
            {
                if version.deleted {
                    return Ok(None);
                }
                return Ok(version
                    .cells
                    .iter()
                    .find(|(known, _)| *known == kid.raw())
                    .and_then(|(_, value)| value.clone()));
            }
        }
        let Some(name) = self.name(kid) else {
            return Ok(None);
        };
        Ok(self
            .source
            .point(ts, id, kid.raw(), &name, &mut ReadCtx::new())?
            .flatten())
    }

    fn read_rows(&self, ts: u64, ids: &[NodeId], kids: &[PropKeyId]) -> Result<Vec<RowRead>> {
        let mut rows: Vec<RowRead> = ids
            .iter()
            .map(|_| RowRead {
                served: false,
                values: vec![None; kids.len()],
            })
            .collect();
        // A key the store does not claim for every row is never answered from
        // its columns: the compact record answers it.
        if !self.serves_at(ts) || kids.iter().any(|&kid| !self.carries(kid)) {
            return Ok(rows);
        }
        // The requested columns in `kids` order, so the typed row read answers
        // each row's values aligned to the caller's key list.
        let keys: Vec<column_source::RequestedKey> = match kids
            .iter()
            .map(|&kid| self.name(kid).map(|name| (kid.raw(), name)))
            .collect::<Option<Vec<_>>>()
        {
            Some(keys) => keys,
            None => return Ok(rows),
        };
        let cells = self.source.row_reads(ts, ids, &keys, &mut ReadCtx::new())?;
        // The overlay lock is taken only when a publication has landed one: an
        // unchanged store answers every batch from the base columns.
        let delta = self
            .delta_present
            .load(Ordering::Acquire)
            .then(|| self.delta.read().unwrap());
        for ((row, cells), &id) in rows.iter_mut().zip(cells).zip(ids) {
            // A publication entry resolves a changed row at this ts: its full
            // carried-key state (a key the entry omits is absent), or the
            // tombstone.
            if let Some(version) = delta.as_ref().and_then(|delta| {
                delta
                    .get(&id)
                    .and_then(|versions| versions.iter().rev().find(|version| version.ts <= ts))
            }) {
                row.served = true;
                if !version.deleted {
                    for (slot, &kid) in kids.iter().enumerate() {
                        row.values[slot] = version
                            .cells
                            .iter()
                            .find(|(known, _)| *known == kid.raw())
                            .and_then(|(_, value)| value.clone());
                    }
                }
                continue;
            }
            // An unchanged row reads the immutable base snapshot; a row the
            // source does not hold is a miss and the compact record answers it.
            if let Some(values) = cells {
                row.served = true;
                row.values = values;
            }
        }
        Ok(rows)
    }

    fn columns(&self, ts: u64, ids: &[NodeId], kids: &[PropKeyId]) -> Result<Option<Vec<Column>>> {
        // A delta row's committed values live in the overlay, not the base
        // columns, so the columnar shape declines while a delta exists.
        if !self.serves_at(ts) || self.has_delta() {
            return Ok(None);
        }
        let mut out = Vec::with_capacity(kids.len());
        let mut read = ReadCtx::new();
        for &kid in kids {
            match self.column_for(ids, kid, &mut read)? {
                Some(column) => out.push(column),
                None => return Ok(None),
            }
        }
        Ok(Some(out))
    }

    fn slice(&self, ts: u64, ids: &[NodeId], kid: PropKeyId) -> Result<Option<Column>> {
        if !self.serves_at(ts) || self.has_delta() {
            return Ok(None);
        }
        self.values_for(ids, kid, &mut ReadCtx::new())
    }

    // The node label list per row, gathered from the sealed label column's
    // decoded group buffers — the `labels(n)` grouping key's batch read. A
    // delta declines the columnar shape exactly as `columns` does.
    fn labels(&self, ts: u64, ids: &[NodeId]) -> Result<Option<Column>> {
        if !self.serves_at(ts) || self.has_delta() {
            return Ok(None);
        }
        self.source.chunk_labels(ids, &mut ReadCtx::new())
    }

    // The whole-node batch read's lean path: each carried key's map, built
    // straight from the decoded typed columns with the carried names resolved
    // once at load. A delta row's values live in the overlay, not the base
    // columns, so a delta declines and the caller's `read_rows` merge answers.
    fn node_maps(&self, ts: u64, ids: &[NodeId]) -> Result<Option<Vec<Option<PropertyMap>>>> {
        if !self.serves_at(ts) || self.has_delta() {
            return Ok(None);
        }
        let carried = Arc::clone(&self.shared_keys.read().unwrap());
        if carried.is_empty() {
            return Ok(None);
        }
        self.source
            .node_maps(ts, ids, &carried, &mut ReadCtx::new())
    }

    // The pushed node predicate answers over the typed group columns with the
    // row-group zone maps pruning first; a decline leaves the executor's row
    // evaluator to answer.
    fn filter(
        &self,
        ts: u64,
        ids: &[NodeId],
        pred: &NodeBytecode,
        consts: &[Value],
        mask: &mut SelectionMask,
    ) -> Result<bool> {
        let answered = self.filter_batch(ts, ids, pred, consts, mask)?;
        if answered {
            self.source.note_filter_pushed();
        }
        Ok(answered)
    }

    // The pushed aggregate fold (ADR-1065): count/sum/avg/min/max per the
    // executor-supplied grouping over the masked rows, answered from the
    // row groups' statistics where a whole group is in the candidate set and
    // otherwise from a decoded typed column. A delta, a float sum/avg, an
    // operation the vectorized evaluator does not answer, or any other
    // declined shape leaves the batch to the executor's decoded fold.
    fn fold(
        &self,
        req: super::prop_store::FoldRequest<'_>,
        sink: &mut TableStorage,
    ) -> Result<bool> {
        let answered = self.fold_batch(req, sink)?;
        if answered {
            self.source.note_fold_pushed();
            #[cfg(feature = "test-hooks")]
            note_store_fold();
        }
        Ok(answered)
    }

    // One carried key column's per-group aggregate answers: the store groups
    // its encoded cells itself, so a keyed aggregate costs one answer per
    // distinct cell of the batch and no per-row key read.
    fn fold_keyed_column(
        &self,
        req: super::prop_store::FoldRequest<'_>,
    ) -> Result<Option<super::prop_store::PushedKeyedAnswers>> {
        let answers = self.column_key_batch(req)?;
        if answers.is_some() {
            self.source.note_fold_pushed();
            #[cfg(feature = "test-hooks")]
            note_store_fold();
        }
        Ok(answers)
    }

    /// The store's PROFILE engagement counters (ADR-1065): the pushed
    /// predicate's and fold's answered batches, the zone-map pruned groups
    /// and the decoded group columns.
    fn pushdown_counters(&self) -> crate::metrics::StorePushdownCounters {
        self.source.pushdown_counters()
    }

    // The `=` / `IN` seek over a carried column: each row group's zone map
    // prunes a value it cannot hold, the rest answer through the same
    // compare kernel the pushed predicate runs, and the matching rows
    // resolve to their ascending ids. A value the kernel cannot order (a
    // float column, a cross-kind value) declines to the index route, as
    // does a delta row's committed state.
    fn equality(
        &self,
        kid: PropKeyId,
        values: &[Value],
        cap: Option<usize>,
    ) -> Result<Option<Vec<NodeId>>> {
        if self.has_delta() || !self.carries(kid) {
            return Ok(None);
        }
        let Some(name) = self.name(kid) else {
            return Ok(None);
        };
        // A null or NaN never equals a stored value (the index's own rule).
        let wanted: Vec<&Value> = values
            .iter()
            .filter(|value| !value.is_null() && !matches!(value, Value::Float(f) if f.is_nan()))
            .collect();
        let limit = cap.map_or(usize::MAX, |cap| cap.saturating_add(1));
        let keys = [(kid.raw(), Arc::clone(&name))];
        let parts = self.source.snapshot();
        let mut read = ReadCtx::new();
        let mut ids: Vec<NodeId> = Vec::new();
        for (part, table) in parts.tables.iter().enumerate() {
            let Some(table) = table.as_deref() else {
                continue;
            };
            for (group, meta) in table.groups().iter().enumerate() {
                if wanted.is_empty() || ids.len() >= limit {
                    return Ok(Some(ids));
                }
                let zone = self.group_zone(&parts, part, group, meta.rows, &keys, 0, &mut read)?;
                let open: Vec<&Value> = wanted
                    .iter()
                    .copied()
                    .filter(|value| equality_verdict(&zone, value) != ZoneAnswer::NoRow)
                    .collect();
                if open.is_empty() {
                    // Every wanted value's zone verdict was NoRow: the
                    // group is pruned whole, before any column read.
                    self.source.note_pruned_group();
                    continue;
                }
                let Some(array) = self.source.array_in(&parts, part, &name, group)? else {
                    continue;
                };
                let mut rows: Vec<usize> = Vec::new();
                let (mut kernels, mut settled) = (0usize, 0usize);
                {
                    let ctx = self.source.execution_ctx(&parts, part, &mut read)?;
                    for value in open {
                        match equality_verdict(&zone, value) {
                            ZoneAnswer::EveryRow => {
                                settled += 1;
                                rows.extend(0..meta.rows);
                            }
                            _ => {
                                let Some(mask) = equality_mask(&array, value, ctx) else {
                                    return Ok(None);
                                };
                                kernels += 1;
                                rows.extend((0..meta.rows).filter(|&row| mask.value(row)));
                            }
                        }
                    }
                }
                self.source.note_group_answer(kernels, settled);
                if rows.is_empty() {
                    continue;
                }
                rows.sort_unstable();
                rows.dedup();
                // A gapped group resolves its rows through the sealed id
                // list; a dense one is its `id_min` offset.
                let gapped = (!meta.dense())
                    .then(|| table.group_ids(group, read.of(table.session())))
                    .transpose()?;
                for row in rows {
                    let id = match &gapped {
                        Some(list) => list[row],
                        None => meta.id_min + row as i64,
                    };
                    ids.push(id);
                    if ids.len() >= limit {
                        return Ok(Some(ids));
                    }
                }
            }
        }
        Ok(Some(ids))
    }

    fn carries(&self, kid: PropKeyId) -> bool {
        self.shared_keys
            .read()
            .unwrap()
            .iter()
            .any(|(known, _)| *known == kid.raw())
    }

    fn serves_at(&self, ts: u64) -> bool {
        // The base snapshot is immutable: an unchanged row reads the same at
        // any timestamp at or after it, and a changed row resolves through the
        // delta overlay. A read below the snapshot declines.
        ts >= self.source.base_ts()
    }

    fn keys(&self) -> Vec<PropKeyId> {
        self.shared_keys
            .read()
            .unwrap()
            .iter()
            .map(|(kid, _)| PropKeyId::from_raw(*kid))
            .collect()
    }

    // The publication feed appends each changed row's committed carried-key
    // state (or its tombstone) to the delta overlay, so a read after the
    // commit resolves the changed row and an unchanged one reads the base.
    fn on_publication(&self, ts: u64, rows: &[PublishedRow]) {
        let shared = Arc::clone(&self.shared_keys.read().unwrap());
        if shared.is_empty() {
            // The store carries no key: nothing to overlay.
            return;
        }
        let mut delta = self.delta.write().unwrap();
        for row in rows {
            let cells: Vec<(u32, Option<Value>)> = shared
                .iter()
                .map(|(kid, _)| {
                    let value = row
                        .props
                        .iter()
                        .find(|(known, _)| known.raw() == *kid)
                        .map(|(_, value)| value.clone());
                    (*kid, value)
                })
                .collect();
            delta.entry(row.id).or_default().push(DeltaRow {
                ts,
                cells,
                deleted: row.deleted,
            });
        }
        self.delta_present.store(true, Ordering::Release);
    }

    fn retained_bytes(&self) -> u64 {
        self.source
            .structure_bytes()
            .saturating_add(self.delta_bytes())
    }

    fn take_pending_charge(&self) -> i64 {
        self.source.take_pending_charge()
    }
}

impl Graph {
    /// The loader's column-batch hook (ADR-1065 point 2): seal one
    /// parquet-wide node part's decoded Arrow batches into a row-group table
    /// and append it to this graph's store — the store is created on the
    /// first part and grows part by part. The batches arrive in file order —
    /// the loader decodes the part's row groups on the load pool and hands
    /// them over as it goes — so the part is never held whole beside the
    /// table; the promoted columns never become `Node`/`PropertyMap` values
    /// here. The compact records are installed from the same batches by the
    /// loader, so both tiers carry the part's rows at this stage.
    pub(crate) fn stage_node_part(
        &self,
        batches: &mut dyn Iterator<Item = Result<RecordBatch>>,
    ) -> Result<()> {
        let Some(first) = batches.next() else {
            return Err(Error::storage(
                "the loader handed no column batches for a node part",
            ));
        };
        let first = first?;
        let schema = first.schema();
        let store = match self.vortex.get() {
            Some(store) => Arc::clone(store),
            None => {
                let store = Arc::new(VortexStore::new(self.commit_ts()));
                let handle = Arc::clone(&store);
                if !self.attach_prop_store(handle) {
                    return Err(Error::storage(
                        "a property store is already attached to this graph",
                    ));
                }
                let _ = self.vortex.set(Arc::clone(&store));
                store
            }
        };
        let table = RowGroupTable::from_arrow_batches(
            schema.as_ref(),
            std::iter::once(Ok(first)).chain(batches),
            column_group_rows(),
        )?;
        store.push_part(table, |name| self.interner.intern_key(name).raw());
        Ok(())
    }

    /// How many parts the attached row-group store holds — the loader tests'
    /// seam and a store-info reader; zero when none is attached.
    #[doc(hidden)]
    pub fn vortex_parts(&self) -> usize {
        self.vortex.get().map_or(0, |store| store.parts())
    }

    /// The attached store's retained bytes as `(compressed file chunks,
    /// decoded caches)`, or `None` when no store is attached — the
    /// memory-bound measurement's seam, so a store's decoded caches are
    /// compared with the one shared budget.
    #[doc(hidden)]
    pub fn vortex_store_structure_split(&self) -> Option<(u64, u64)> {
        self.vortex.get().map(|store| store.structure_split())
    }

    /// The attached store's one shared decode budget, or `None` when no store
    /// is attached — the memory-bound measurement's seam.
    #[doc(hidden)]
    pub fn vortex_store_decode_budget(&self) -> Option<u64> {
        self.vortex.get().map(|store| store.decode_budget())
    }

    /// The attached store's read counters, or `None` when none is attached —
    /// the A/B harness and profiler's read-cost attribution.
    #[doc(hidden)]
    pub fn vortex_store_counters(&self) -> Option<VortexStoreCounters> {
        self.vortex.get().map(|store| store.counters())
    }

    /// The attached store's batched row read, as `(served, values)` per id —
    /// the loader parity tests' read of what the store itself answers, beside
    /// the query path's merged view. `None` when no store is attached or it
    /// does not serve `ts`.
    #[doc(hidden)]
    pub fn vortex_read_rows(
        &self,
        ts: u64,
        ids: &[NodeId],
        kids: &[PropKeyId],
    ) -> Result<Option<Vec<StoreRowRead>>> {
        let Some(store) = self.vortex.get() else {
            return Ok(None);
        };
        if !store.serves_at(ts) {
            return Ok(None);
        }
        let rows = store.read_rows(ts, ids, kids)?;
        Ok(Some(
            rows.into_iter()
                .map(|row| (row.served, row.values))
                .collect(),
        ))
    }
}

/// The store's one error shape: a typed storage error naming the store.
pub(super) fn vortex_error(error: impl std::fmt::Display) -> Error {
    Error::storage(format!("vortex store: {error}"))
}

#[cfg(test)]
mod filter_tests;
#[cfg(test)]
mod fold_tests;
#[cfg(test)]
mod read_bounds_tests;
#[cfg(test)]
mod tests;
