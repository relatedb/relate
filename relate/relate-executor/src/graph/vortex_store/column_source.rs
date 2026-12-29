//! The column source over row-group tables (ADR-1065 step 30): one
//! [`RowGroupTable`] per checkpoint part, served per row group — the group's
//! id range, a decoded typed [`Column`] for a key, and the group's zone
//! (min, max, null count) read from the file's own statistics. Decoded
//! groups live in a byte-bounded cache, so a key that is Int-promoted in one
//! part and residual in a second is answered for each part correctly, and
//! reading one group at a time never holds a whole column. A part's zone
//! vector and its groups' id lists are decoded once and cached beside the
//! groups, charged the same way.
//!
//! The source owns no graph and no dispatch: the loader, the batched read and
//! the store's rows/gathers build on it. Its retained bytes — the sealed
//! files' compressed chunks and every bounded decode cache — are what the
//! store reports as [`super::VortexStore`]'s retained size.
//!
//! The source answers a single immutable snapshot, stamped with the
//! checkpoint's commit timestamp at load (ADR-1065 point 6): a read below that
//! stamp declines, and every timestamp at or after it reads the same base — an
//! unchanged row is immutable, so it reads the same at any later timestamp.
//! A row a commit changed resolves through [`super::VortexStore`]'s delta
//! overlay, which wraps this source.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, RwLock};

use relate_core::atomic64::{AtomicI64, AtomicU64};
use relate_core::{Error, NodeId, Result, Value};
use vortex::array::{ArrayRef, VortexSessionExecute};

use crate::exec::chunk::Column;

use super::row_group::{GroupZone, RowGroupTable};

mod caches;
use caches::{column_bytes, zone_bytes, Cache, CacheKey, LabelKey, LeafKey, ZoneKey};

mod chunk;
mod column;
// The per-(part, column, group) decoded block reader (ADR-1065's cold read).
mod leaf;
// The N-id batch read's span decode (ADR-1065 point 3).
mod row_batch;

/// One requested carried key: its interned id and its column name.
pub(in crate::graph::vortex_store) type RequestedKey = (u32, Arc<str>);

/// One group column a batch gather reads: a promoted key, or the node
/// label list (a part-wide column, never interned as a key).
#[derive(Clone, Copy)]
pub(super) enum GroupColumn<'a> {
    Key(u32, &'a str),
    Labels,
}

/// One decoded cell as the store's absent-or-present shape: a null slot has
/// no value.
pub(super) fn present(value: Value) -> Option<Value> {
    if value.is_null() {
        None
    } else {
        Some(value)
    }
}

/// Whether an ascending run of group-relative rows advances one row at a
/// time and holds at least two: a scan chunk inside one row group, a whole
/// group, an `id(n)` range. Such a run reads the group's typed column once
/// — the one rule the pushed fold and the batch reads share — where a single
/// row (the point read's lean shape) and a scattered selection read only
/// their requested cells, bounded by the ids they name.
pub(super) fn contiguous(rows: impl Iterator<Item = usize>) -> bool {
    let mut count = 0usize;
    let mut last: Option<usize> = None;
    for row in rows {
        if last.is_some_and(|prev| row != prev + 1) {
            return false;
        }
        last = Some(row);
        count += 1;
    }
    count >= 2
}

/// The row-group column source: the current parts snapshot (each with its own
/// decoded caches), the promoted keys it carries, and the decoded caches'
/// byte budget.
pub(crate) struct ColumnSource {
    /// The installed parts with their caches, one immutable snapshot: a read
    /// keeps the snapshot it started with, so its table and its decoded
    /// column can never come from two different restores.
    parts: RwLock<Arc<Parts>>,
    budget: u64,
    /// The snapshot this source answers FROM — the checkpoint's commit
    /// timestamp at load (ADR-1065 point 6). A read at any other timestamp
    /// declines, and the compact records answer.
    base_ts: u64,
    /// The retained bytes a staged part added since the last drain. A
    /// snapshot's own cache growth is noted on its [`Parts`]; both are taken
    /// together in [`Self::take_pending_charge`], so concurrent callers drain
    /// disjoint sums.
    pending_charge: AtomicI64,
    /// The generation `parts` was last replaced at — a staged part bumps it,
    /// so a thread's cached snapshot is retired exactly when the parts move.
    generation: AtomicU64,
    /// The group-column decodes this source actually performed — a
    /// production PROFILE counter (`store_decoded_groups`, ADR-1065) and
    /// the batch read's one-decode-per-touched-group proof.
    decoded_groups: AtomicU64,
    /// The batches this source's pushed predicate answered from its
    /// encoded group columns (the production `store_filter_pushed`).
    filter_pushed: AtomicU64,
    /// The batches this source's pushed aggregate fold answered (the
    /// production `store_fold_pushed`).
    fold_pushed: AtomicU64,
    /// The compare kernels the pushed predicate ran over encoded group
    /// arrays (the encoded-path test's probe).
    #[cfg(test)]
    encoded_compares: AtomicI64,
    /// The key slots the zone map settled without a column read (the
    /// zone-settled-conjunct test's probe).
    #[cfg(test)]
    settled_slots: AtomicI64,
    /// The row groups a zone map pruned whole, before any column read —
    /// a production PROFILE counter (`store_zone_pruned`, ADR-1065) and
    /// the pruning test's probe.
    zone_pruned: AtomicU64,
    /// Whether the retained bytes moved since the last
    /// [`Self::take_pending_charge`] — the drain's gate, shared with the
    /// parts snapshot so a cache change on either side opens it. An
    /// unchanged store's batch pays one relaxed load and no ledger work.
    charge_dirty: Arc<AtomicBool>,
    /// The store-side read counters ([`super::VortexStoreCounters`]): block
    /// reader cache hits/misses/evictions, chunk decodes, and property cells
    /// decoded — a cursor hit, or a cell read out of a group's chunk array.
    leaf_hits: AtomicU64,
    leaf_misses: AtomicU64,
    leaf_evictions: AtomicU64,
    chunk_decodes: AtomicU64,
    cursor_cells: AtomicU64,
    decoded_cells: AtomicU64,
    /// The parts-snapshot takes that acquired [`Self::parts`]' lock (the
    /// thread-local cache's misses), the decoded-cache lock acquisitions,
    /// the zone-table decodes and the typed group columns built — the
    /// test-only bookkeeping a batch's per-id bound is read from.
    #[cfg(test)]
    snapshot_locks: AtomicU64,
    #[cfg(test)]
    cache_locks: AtomicU64,
    #[cfg(test)]
    zone_decodes: AtomicU64,
    #[cfg(test)]
    typed_buffers: AtomicU64,
    /// The charge seam's polls and the polls that took a pending growth (the
    /// dirty gate's open calls) — a test counter proving the per-batch drain
    /// is one gate check and drains each growth once.
    #[cfg(test)]
    charge_polls: AtomicU64,
    #[cfg(test)]
    charge_drains: AtomicU64,
}

/// The test-only read bookkeeping [`ColumnSource::test_counts`] answers:
/// lock acquisitions and decodes a counter test bounds per touched group,
/// never per id.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SourceTestCounts {
    pub(super) snapshot_locks: u64,
    pub(super) cache_locks: u64,
    pub(super) zone_decodes: u64,
    pub(super) typed_buffers: u64,
    pub(super) charge_polls: u64,
    pub(super) charge_drains: u64,
}

/// One immutable set of parts with the decoded caches that belong to exactly
/// those tables.
pub(super) struct Parts {
    pub(super) tables: Vec<Option<Arc<RowGroupTable>>>,
    cache: Mutex<Cache<CacheKey, Column>>,
    /// The cold read's decoded block readers, one per `(part, column, group)`:
    /// a point, whole-node or span read of a group decodes the chunk's
    /// serialized array once, and a repeat read of the same group probes the
    /// decoded array instead of re-parsing its flatbuffer and statistics
    /// (ADR-1065's synchronous cold read).
    leaves: Mutex<Cache<LeafKey, vortex::array::ArrayRef>>,
    /// The zone vectors, one per `(part, kid)`: the file's whole statistics
    /// table decoded once, so every group's zone lookup reads the vector
    /// instead of re-decoding it.
    zones: Mutex<Cache<ZoneKey, Vec<GroupZone>>>,
    /// The decoded label-list group columns, one per `(part, group)`: the
    /// label list is a part-wide column, so it is cached beside the kid-keyed
    /// group columns rather than under a fabricated id.
    labels: Mutex<Cache<LabelKey, Column>>,
    /// The ascending id lists, one per `(part, group)`: decoded once for the
    /// batched read's per-id binary search.
    group_ids: Mutex<Cache<(usize, usize), Vec<i64>>>,
    /// The retained bytes this snapshot's caches grew or shrank since the
    /// last drain, as one running sum.
    pending_charge: AtomicI64,
    /// The source's charge-dirty gate, shared with it: a cache change here
    /// opens the gate the next batch drain checks.
    charge_dirty: Arc<AtomicBool>,
}

impl Parts {
    /// A snapshot with empty caches over `tables`.
    fn of(tables: Vec<Option<Arc<RowGroupTable>>>, charge_dirty: Arc<AtomicBool>) -> Parts {
        Parts {
            tables,
            cache: Mutex::new(Cache::default()),
            leaves: Mutex::new(Cache::default()),
            zones: Mutex::new(Cache::default()),
            labels: Mutex::new(Cache::default()),
            group_ids: Mutex::new(Cache::default()),
            pending_charge: AtomicI64::new(0),
            charge_dirty,
        }
    }

    /// Note a change to this snapshot's cache bytes for the next drain,
    /// opening the drain's gate.
    fn note_retained(&self, delta: i64) {
        if delta != 0 {
            self.pending_charge
                .fetch_add(delta, AtomicOrdering::Relaxed);
            self.charge_dirty.store(true, AtomicOrdering::Release);
        }
    }

    /// Every cache's resident bytes: the group columns, the label lists, the
    /// cold read's block readers, the zone vectors and the group id lists.
    fn decoded_bytes(&self) -> u64 {
        let cache = self.cache.lock().unwrap().bytes;
        let labels = self.labels.lock().unwrap().bytes;
        let leaves = self.leaves.lock().unwrap().bytes;
        let zones = self.zones.lock().unwrap().bytes;
        let group_ids = self.group_ids.lock().unwrap().bytes;
        cache
            .saturating_add(labels)
            .saturating_add(leaves)
            .saturating_add(zones)
            .saturating_add(group_ids)
    }
}

impl std::fmt::Debug for ColumnSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ColumnSource")
            .field("parts", &self.parts())
            .field("budget", &self.budget)
            .finish_non_exhaustive()
    }
}

impl ColumnSource {
    /// A source over `tables` (one per part) with a decoded-group cache of at
    /// most `budget` bytes, answering from the snapshot stamped `base_ts`.
    pub(super) fn new(tables: Vec<RowGroupTable>, budget: u64, base_ts: u64) -> ColumnSource {
        let tables = tables
            .into_iter()
            .map(|table| Some(Arc::new(table)))
            .collect();
        let charge_dirty = Arc::new(AtomicBool::new(false));
        ColumnSource {
            parts: RwLock::new(Arc::new(Parts::of(tables, Arc::clone(&charge_dirty)))),
            budget,
            base_ts,
            pending_charge: AtomicI64::new(0),
            generation: AtomicU64::new(0),
            decoded_groups: AtomicU64::new(0),
            filter_pushed: AtomicU64::new(0),
            fold_pushed: AtomicU64::new(0),
            #[cfg(test)]
            encoded_compares: AtomicI64::new(0),
            #[cfg(test)]
            settled_slots: AtomicI64::new(0),
            zone_pruned: AtomicU64::new(0),
            charge_dirty,
            leaf_hits: AtomicU64::new(0),
            leaf_misses: AtomicU64::new(0),
            leaf_evictions: AtomicU64::new(0),
            chunk_decodes: AtomicU64::new(0),
            cursor_cells: AtomicU64::new(0),
            decoded_cells: AtomicU64::new(0),
            #[cfg(test)]
            snapshot_locks: AtomicU64::new(0),
            #[cfg(test)]
            cache_locks: AtomicU64::new(0),
            #[cfg(test)]
            zone_decodes: AtomicU64::new(0),
            #[cfg(test)]
            typed_buffers: AtomicU64::new(0),
            #[cfg(test)]
            charge_polls: AtomicU64::new(0),
            #[cfg(test)]
            charge_drains: AtomicU64::new(0),
        }
    }

    /// Note one decoded-cache lock acquisition — a test counter; a no-op
    /// outside tests. A batch's lock traffic is bounded by the groups it
    /// touches, never by its ids.
    fn note_cache_lock(&self) {
        #[cfg(test)]
        self.cache_locks.fetch_add(1, AtomicOrdering::Relaxed);
    }

    /// Note one zone-table decode (a test counter; a no-op outside tests).
    fn note_zone_decode(&self) {
        #[cfg(test)]
        self.zone_decodes.fetch_add(1, AtomicOrdering::Relaxed);
    }

    /// Note one typed group column built (a test counter; a no-op outside
    /// tests): the one typed buffer a touched group costs.
    fn note_typed_buffer(&self) {
        #[cfg(test)]
        self.typed_buffers.fetch_add(1, AtomicOrdering::Relaxed);
    }

    /// The test-only read bookkeeping at this instant.
    #[cfg(test)]
    pub(super) fn test_counts(&self) -> SourceTestCounts {
        use std::sync::atomic::Ordering::Relaxed;
        SourceTestCounts {
            snapshot_locks: self.snapshot_locks.load(Relaxed),
            cache_locks: self.cache_locks.load(Relaxed),
            zone_decodes: self.zone_decodes.load(Relaxed),
            typed_buffers: self.typed_buffers.load(Relaxed),
            charge_polls: self.charge_polls.load(Relaxed),
            charge_drains: self.charge_drains.load(Relaxed),
        }
    }

    /// The store-side read counters at this instant.
    pub(crate) fn counters(&self) -> super::VortexStoreCounters {
        use std::sync::atomic::Ordering::Relaxed;
        super::VortexStoreCounters {
            leaf_hits: self.leaf_hits.load(Relaxed),
            leaf_misses: self.leaf_misses.load(Relaxed),
            leaf_evictions: self.leaf_evictions.load(Relaxed),
            chunk_decodes: self.chunk_decodes.load(Relaxed),
            cursor_cells: self.cursor_cells.load(Relaxed),
            decoded_cells: self.decoded_cells.load(Relaxed),
        }
    }

    /// The snapshot stamp this source answers from — the checkpoint's commit
    /// timestamp at load.
    pub(crate) fn base_ts(&self) -> u64 {
        self.base_ts
    }

    /// Append one staged part (the loader hands a part at a time), charging
    /// its compressed chunks. The snapshot's caches are empty during a
    /// restore, so a fresh snapshot loses nothing.
    pub(super) fn push_table(&self, table: RowGroupTable) {
        let mut guard = self.parts.write().unwrap();
        let mut tables = guard.tables.clone();
        tables.push(Some(Arc::new(table)));
        let added = tables
            .last()
            .and_then(|table| table.as_ref())
            .map_or(0, |table| table.file_bytes());
        *guard = Arc::new(Parts::of(tables, self.dirty_gate()));
        drop(guard);
        self.generation.fetch_add(1, AtomicOrdering::Release);
        self.note_retained(added as i64);
    }

    /// The current parts snapshot — one `Arc`, so a read sees the tables and
    /// their caches together. A statement's reads resolve the same snapshot
    /// many times per row; the thread-local caches it against the source's
    /// generation, so the parts lock is taken once per generation, not once
    /// per read.
    pub(super) fn snapshot(&self) -> Arc<Parts> {
        thread_local! {
            static SNAPSHOT: std::cell::RefCell<Option<(usize, u64, Arc<Parts>)>> =
                const { std::cell::RefCell::new(None) };
        }
        let key = self as *const ColumnSource as usize;
        let generation = self.generation.load(AtomicOrdering::Acquire);
        SNAPSHOT.with(|cell| {
            let mut slot = cell.borrow_mut();
            if let Some((known, cached_generation, parts)) = slot.as_ref() {
                if *known == key && *cached_generation == generation {
                    return Arc::clone(parts);
                }
            }
            #[cfg(test)]
            self.snapshot_locks.fetch_add(1, AtomicOrdering::Relaxed);
            let parts = self.parts.read().unwrap().clone();
            *slot = Some((key, generation, Arc::clone(&parts)));
            parts
        })
    }

    /// Take the retained-bytes change since the last drain: the current
    /// snapshot's cache growth beside the staged parts' updates. Each mutation
    /// noted its exact delta, so concurrent callers take disjoint shares and
    /// every byte is charged once. Gated by [`Self::charge_dirty`]: a store
    /// whose caches have not moved since the last drain answers `0` without
    /// touching either sum, so an unchanged batch's drain is one relaxed
    /// load.
    pub(crate) fn take_pending_charge(&self) -> i64 {
        #[cfg(test)]
        self.charge_polls.fetch_add(1, AtomicOrdering::Relaxed);
        if !self.charge_dirty.swap(false, AtomicOrdering::AcqRel) {
            return 0;
        }
        #[cfg(test)]
        self.charge_drains.fetch_add(1, AtomicOrdering::Relaxed);
        let caches = self
            .snapshot()
            .pending_charge
            .swap(0, AtomicOrdering::Relaxed);
        let maps = self.pending_charge.swap(0, AtomicOrdering::Relaxed);
        caches.saturating_add(maps)
    }

    /// Note a change to the source-level retained bytes — a staged part's
    /// compressed chunks — for the next drain, opening the drain's gate.
    fn note_retained(&self, delta: i64) {
        if delta != 0 {
            self.pending_charge
                .fetch_add(delta, AtomicOrdering::Relaxed);
            self.charge_dirty.store(true, AtomicOrdering::Release);
        }
    }

    /// The drain's gate, shared with the parts snapshot a cache change
    /// opens it on.
    fn dirty_gate(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.charge_dirty)
    }

    /// The retained bytes: the parts' compressed chunks and every decoded
    /// cache.
    pub(crate) fn structure_bytes(&self) -> u64 {
        let parts = self.snapshot();
        let compressed: u64 = parts
            .tables
            .iter()
            .flatten()
            .map(|table| table.file_bytes())
            .sum();
        compressed.saturating_add(parts.decoded_bytes())
    }

    /// The promoted key names every part carries: the keys this source
    /// answers for every row it serves. A key promoted in one part and
    /// residual in another has no column in the residual part's rows, so the
    /// source must not claim it — the compact record is the one complete copy
    /// at this stage. Empty when there is no part.
    pub(super) fn shared_key_names(&self) -> Vec<Arc<str>> {
        let parts = self.snapshot();
        let mut tables = parts.tables.iter().flatten();
        let Some(first) = tables.next() else {
            return Vec::new();
        };
        let rest: Vec<&Arc<RowGroupTable>> = tables.collect();
        first
            .column_names()
            .filter(|name| rest.iter().all(|table| table.column_kind(name).is_some()))
            .map(Arc::from)
            .collect()
    }

    /// One group's zone (min, max, null count) for `key`, read from the
    /// file's statistics — no column data is decoded. `None` when the part
    /// does not carry the key.
    #[cfg(test)]
    pub(super) fn zone(
        &self,
        part: usize,
        kid: u32,
        key: &str,
        group: usize,
    ) -> Result<Option<GroupZone>> {
        let parts = self.snapshot();
        self.zone_in(&parts, part, kid, key, group)
    }

    /// [`Self::zone`] over one snapshot: the batched paths hold one snapshot
    /// across their zone lookups so the tables and their caches stay one base.
    pub(super) fn zone_in(
        &self,
        parts: &Parts,
        part: usize,
        kid: u32,
        key: &str,
        group: usize,
    ) -> Result<Option<GroupZone>> {
        let table = part_table(&parts.tables, part)?;
        if table.column_kind(key).is_none() {
            return Ok(None);
        }
        Ok(self.zone_vector(parts, part, kid, key)?.get(group).cloned())
    }

    /// One row group's row count — the denominator of a zone's non-null
    /// presence fact.
    pub(super) fn group_rows(&self, parts: &Parts, part: usize, group: usize) -> Result<usize> {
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
    ) -> Result<Arc<Vec<GroupZone>>> {
        let cache_key: ZoneKey = (part, kid);
        self.note_cache_lock();
        if let Some(hit) = parts.zones.lock().unwrap().get(&cache_key) {
            return Ok(hit);
        }
        let zones = Arc::new(part_table(&parts.tables, part)?.group_stats(key)?);
        self.note_zone_decode();
        let size = zone_bytes(&zones);
        self.note_cache_lock();
        let mut cache = parts.zones.lock().unwrap();
        let before = cache.bytes;
        cache.insert(cache_key, Arc::clone(&zones), size, self.budget);
        let after = cache.bytes;
        drop(cache);
        parts.note_retained(after as i64 - before as i64);
        Ok(zones)
    }

    /// One group's ascending node ids, decoded once per `(part, group)` and
    /// cached for the batched read's per-id binary search and the point
    /// read's fallback over a gapped group.
    fn group_id_list(&self, parts: &Parts, part: usize, group: usize) -> Result<Arc<Vec<i64>>> {
        let cache_key = (part, group);
        self.note_cache_lock();
        if let Some(hit) = parts.group_ids.lock().unwrap().get(&cache_key) {
            return Ok(hit);
        }
        let ids = Arc::new(part_table(&parts.tables, part)?.group_ids(group)?);
        let size = (ids.len() as u64).saturating_mul(std::mem::size_of::<i64>() as u64);
        self.note_cache_lock();
        let mut cache = parts.group_ids.lock().unwrap();
        let before = cache.bytes;
        cache.insert(cache_key, Arc::clone(&ids), size, self.budget);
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
    pub(super) fn column(
        &self,
        part: usize,
        kid: u32,
        key: &str,
        group: usize,
    ) -> Result<Option<Arc<Column>>> {
        let parts = self.snapshot();
        self.column_in(&parts, part, group, GroupColumn::Key(kid, key))
    }

    /// [`Self::column`] over one snapshot: the decode and the cache insert
    /// read and write the same snapshot, so the table and its caches stay one
    /// base.
    pub(super) fn column_in(
        &self,
        parts: &Parts,
        part: usize,
        group: usize,
        column: GroupColumn<'_>,
    ) -> Result<Option<Arc<Column>>> {
        match column {
            GroupColumn::Key(kid, key) => self.key_column_in(parts, part, kid, key, group),
            GroupColumn::Labels => self.labels_column_in(parts, part, group),
        }
    }

    /// One promoted key's decoded group column, from the group's decoded array
    /// (the block reader when the chunk is one serialized array, else a
    /// single-column scan of the group's rows) through one bulk typed decode —
    /// never an `execute_scalar` + `Value` per row, and never a per-call scan
    /// setup when the block reader answers.
    fn key_column_in(
        &self,
        parts: &Parts,
        part: usize,
        kid: u32,
        key: &str,
        group: usize,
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
        // The block reader first: the chunk's serialized array decoded once,
        // its group's rows sliced out — no Vortex scan per column. A chunk
        // that is not one serialized array (a dictionary's separate leaves)
        // falls to the group's single-column scan.
        let (array, first) = match self.block_array(parts, index, part, group)? {
            Some(array) => (array, table.leaf_offset(index, group).unwrap_or(0)),
            None => (table.group_field(key, group)?, 0),
        };
        self.decoded_groups.fetch_add(1, AtomicOrdering::Relaxed);
        // A column with no zone table (a constant column the writer wholly
        // encoded) folds its zone over the decoded buffer; every other column
        // is seeded from its statistics.
        let zone = self.zone_in(parts, part, kid, key, group)?;
        let column = Arc::new(column::build_column(
            kind,
            &array,
            first,
            rows,
            zone.as_ref(),
            table.session(),
        )?);
        self.note_typed_buffer();
        let size = column_bytes(&column);
        self.note_cache_lock();
        let mut cache = parts.cache.lock().unwrap();
        let before = cache.bytes;
        cache.insert(cache_key, Arc::clone(&column), size, self.budget);
        let after = cache.bytes;
        drop(cache);
        parts.note_retained(after as i64 - before as i64);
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
    pub(super) fn group_cells(
        &self,
        parts: &Parts,
        part: usize,
        group: usize,
        column: GroupColumn<'_>,
        rows: &[usize],
    ) -> Result<Option<Vec<Option<Value>>>> {
        // A contiguous run reads the group's decoded typed column once (the
        // typed buffer per touched group) and takes its cells from that
        // buffer, instead of materializing each cell from the chunk; a
        // scattered selection keeps the per-cell read, bounded by the rows
        // it names.
        if contiguous(rows.iter().copied()) {
            if let Some(column) = self.column_in(parts, part, group, column)? {
                return Ok(Some(
                    rows.iter()
                        .map(|&row| present(column.value_at(row)))
                        .collect(),
                ));
            }
        }
        match column {
            GroupColumn::Key(kid, key) => self.key_cells(parts, part, kid, key, group, rows),
            // The label list is a part-wide row-built column, not a promoted
            // chunk: its decoded group column answers, indexed per cell.
            GroupColumn::Labels => {
                let Some(column) = self.labels_column_in(parts, part, group)? else {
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
    fn key_cells(
        &self,
        parts: &Parts,
        part: usize,
        kid: u32,
        key: &str,
        group: usize,
        rows: &[usize],
    ) -> Result<Option<Vec<Option<Value>>>> {
        // One row is the whole-node point read's shape: the single-cell body
        // answers it without the rows/absolute/output buffers.
        if let [row] = rows {
            return Ok(self
                .key_cell(parts, part, group, kid, key, *row)?
                .map(|cell| vec![cell]));
        }
        let table = part_table(&parts.tables, part)?;
        let Some(index) = table.column_index(key) else {
            return Ok(None);
        };
        let Some(array) = self.block_array(parts, index, part, group)? else {
            // A chunk that is not one serialized array: the decoded group
            // column answers, still read at the requested cells alone.
            let Some(column) = self.key_column_in(parts, part, kid, key, group)? else {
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
        let cells = table.probed_cells(&array, kid, &absolute)?;
        self.decoded_cells
            .fetch_add(cells.len() as u64, AtomicOrdering::Relaxed);
        Ok(Some(cells))
    }

    /// One promoted key's **encoded** group array: the block reader's chunk
    /// array sliced to the group's rows, or the group's single-column scan
    /// when the chunk is not one serialized array — the array the pushed
    /// predicate's compare kernels run on, never the typed [`Column`] decode.
    /// `None` when the part does not carry the key.
    pub(super) fn array_in(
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
                let array = array
                    .slice(first..first + rows)
                    .map_err(super::vortex_error)?;
                Ok(Some(array))
            }
            None => Ok(Some(table.group_field(key, group)?)),
        }
    }

    /// The group's decoded array from the block reader, decoding and caching
    /// the chunk's serialized array on first use — `None` when the chunk is
    /// not one serialized array (the scan fallback answers).
    fn block_array(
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
        let values = table.read_group(label_column, group)?;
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
        cache.insert(cache_key, Arc::clone(&column), size, self.budget);
        let after = cache.bytes;
        drop(cache);
        parts.note_retained(after as i64 - before as i64);
        Ok(Some(column))
    }

    /// The store's PROFILE engagement counters at this instant (ADR-1065):
    /// the pushed predicate's and fold's answered batches, the zone-map
    /// pruned groups and the decoded group columns.
    pub(crate) fn pushdown_counters(&self) -> crate::metrics::StorePushdownCounters {
        use std::sync::atomic::Ordering::Relaxed;
        crate::metrics::StorePushdownCounters {
            filter_pushed: self.filter_pushed.load(Relaxed),
            fold_pushed: self.fold_pushed.load(Relaxed),
            zone_pruned: self.zone_pruned.load(Relaxed),
            decoded_groups: self.decoded_groups.load(Relaxed),
        }
    }

    /// Note one predicate batch the store answered (the production
    /// `store_filter_pushed`).
    pub(super) fn note_filter_pushed(&self) {
        self.filter_pushed.fetch_add(1, AtomicOrdering::Relaxed);
    }

    /// Note one aggregate batch the store answered (the production
    /// `store_fold_pushed`).
    pub(super) fn note_fold_pushed(&self) {
        self.fold_pushed.fetch_add(1, AtomicOrdering::Relaxed);
    }

    /// How many group columns this source decoded (the decode-count test's
    /// probe).
    #[cfg(test)]
    pub(super) fn decodes(&self) -> usize {
        usize::try_from(self.decoded_groups.load(AtomicOrdering::Relaxed)).unwrap_or(0)
    }

    /// Note one mixed group's vectorized answer: the compare kernels it ran
    /// over encoded group arrays and the key slots its zone map settled
    /// without a read (the encoded-path test's probes; a no-op outside tests).
    pub(super) fn note_group_answer(&self, _kernels: usize, _settled: usize) {
        #[cfg(test)]
        {
            self.encoded_compares
                .fetch_add(_kernels as i64, AtomicOrdering::Relaxed);
            self.settled_slots
                .fetch_add(_settled as i64, AtomicOrdering::Relaxed);
        }
    }

    /// How many compare kernels ran over encoded group arrays (the
    /// encoded-path test's probe).
    #[cfg(test)]
    pub(super) fn encoded_compares(&self) -> usize {
        usize::try_from(self.encoded_compares.load(AtomicOrdering::Relaxed)).unwrap_or(0)
    }

    /// How many key slots the zone map settled without a column read (the
    /// zone-settled-conjunct test's probe).
    #[cfg(test)]
    pub(super) fn settled_slots(&self) -> usize {
        usize::try_from(self.settled_slots.load(AtomicOrdering::Relaxed)).unwrap_or(0)
    }

    /// Note one row group a zone map pruned whole — the production
    /// `store_zone_pruned` and the pruning test's probe.
    pub(super) fn note_pruned_group(&self) {
        self.zone_pruned.fetch_add(1, AtomicOrdering::Relaxed);
    }

    /// How many row groups a zone map pruned whole, before any column read
    /// (the pruning test's probe).
    #[cfg(test)]
    pub(super) fn zone_pruned(&self) -> usize {
        usize::try_from(self.zone_pruned.load(AtomicOrdering::Relaxed)).unwrap_or(0)
    }

    /// One fresh execution context for the part's Vortex session — the
    /// compare kernels and validity masks execute in it.
    pub(super) fn execution_ctx(
        &self,
        parts: &Parts,
        part: usize,
    ) -> Result<vortex::array::ExecutionCtx> {
        Ok(part_table(&parts.tables, part)?
            .session()
            .create_execution_ctx())
    }

    /// The decoded caches' resident bytes (the tests' bound check).
    #[cfg(test)]
    pub(super) fn decoded_bytes(&self) -> u64 {
        self.snapshot().decoded_bytes()
    }

    /// The byte budget each decoded cache is bounded by (the tests' bound
    /// check).
    #[cfg(test)]
    pub(super) fn budget(&self) -> u64 {
        self.budget
    }

    /// The source's parts count — how many shard parts the loader staged.
    pub(crate) fn parts(&self) -> usize {
        self.snapshot().tables.iter().flatten().count()
    }
}

/// The located rows bucketed by the row group that holds them: each
/// `(part, group)`'s `(batch index, row)` members in index order, so a batch
/// decodes one group's columns once and answers every member from them. A row
/// no part holds ([`ColumnSource::locate`]'s `None`) contributes no member; a
/// caller that must place every row it names checks that before bucketing.
pub(super) fn bucket_rows(
    located: &[Option<(usize, usize, usize)>],
    indices: impl Iterator<Item = usize>,
) -> BTreeMap<(usize, usize), Vec<(usize, usize)>> {
    let mut buckets: BTreeMap<(usize, usize), Vec<(usize, usize)>> = BTreeMap::new();
    for index in indices {
        if let Some((part, group, row)) = located[index] {
            buckets.entry((part, group)).or_default().push((index, row));
        }
    }
    buckets
}

/// One part of an `Arc` snapshot, or the typed out-of-range error.
fn part_table(tables: &[Option<Arc<RowGroupTable>>], part: usize) -> Result<&RowGroupTable> {
    tables
        .get(part)
        .and_then(|table| table.as_deref())
        .ok_or_else(|| Error::storage(format!("column source part {part} is gone")))
}

/// The one `(part, group)` every ascending `id` falls in, when a single
/// group holds them all — the scan batch's shape, which lets the pushed
/// filter answer a batch from that group's zone before locating a row.
pub(super) fn batch_group(parts: &Parts, ids: &[NodeId]) -> Option<(usize, usize)> {
    let (first, last) = (*ids.first()?, *ids.last()?);
    if ids.windows(2).any(|pair| pair[0] > pair[1]) {
        return None;
    }
    let first = group_in(&parts.tables, first)?;
    (group_in(&parts.tables, last)? == first).then_some(first)
}

/// The `(part, group)` whose id lane holds `id` over one snapshot.
pub(super) fn group_in(
    tables: &[Option<Arc<RowGroupTable>>],
    id: NodeId,
) -> Option<(usize, usize)> {
    for (part, table) in tables.iter().enumerate().rev() {
        let Some(table) = table else { continue };
        let groups = table.groups();
        let group = groups.partition_point(|meta| meta.id_max < id);
        if let Some(meta) = groups.get(group) {
            if id >= meta.id_min {
                return Some((part, group));
            }
        }
    }
    None
}
