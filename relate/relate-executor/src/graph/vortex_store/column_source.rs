//! The column source over row-group tables (ADR-0734 step 30): one
//! [`RowGroupTable`] per checkpoint part, served per row group — the group's
//! id range, a decoded typed [`Column`] for a key, and the group's zone
//! (min, max, null count) read from the file's own statistics. Decoded
//! groups live in a byte-bounded cache, so a key that is Int-promoted in one
//! part and residual or another type in a second is answered for each part
//! correctly, and reading one group at a time never holds a whole column. A
//! part's zone vector and its groups' id lists are decoded once and cached
//! beside the groups, charged the same way.
//!
//! The source owns no graph and no dispatch: the loader, the batched read and
//! the operator variants (ADR-0734 points 3 and 8) build on it. Its retained
//! bytes — the sealed files' compressed chunks, every bounded decode cache and
//! the delta — are what `Graph::structure_bytes` counts once a source is
//! attached (point 9); each mutation notes its exact delta for the drain, so
//! the charge never races a concurrent reader.
//!
//! The source answers only for ids unchanged since attach (point 6): it is
//! stamped with its base timestamp, and every commit feeds it the ids it
//! wrote or deleted. A serving check (`serves_batch`, `unserved`) gates each
//! columnar path, so such an id comes from the compact or live tier and its
//! row group is never zone-skipped or zone-folded.
//!
//! A seal swaps a rewritten part in as one immutable [`Parts`] snapshot that
//! carries its own decoded caches (point 6). A reader that took the old
//! snapshot keeps its own tables *and* its own caches, so neither can mix
//! with a table installed by the swap — the cache-poisoning ABA an
//! independent clear-beside-the-swap invites.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, RwLock};

use relate_core::{Error, NodeId, Result, Value};

use crate::exec::chunk::{Column, ColumnZone};
use crate::graph::prop_read::{present, ColumnGroup, ZoneGroup};

#[cfg(test)]
use super::row_group::GroupMeta;
use super::row_group::{GroupZone, PromotedKind, RowGroupTable, RowPatch};

mod caches;
use caches::{column_bytes, zone_bytes, Cache, CacheKey};

mod chunk;
mod column;
use column::build_column;

/// One delta entry's retained bytes: the changed id plus its commit stamp.
const DELTA_ENTRY_BYTES: u64 = (std::mem::size_of::<NodeId>() + std::mem::size_of::<u64>()) as u64;

/// The retained bytes a delta-map change of `before` -> `after` entries adds.
fn entry_delta(before: usize, after: usize) -> i64 {
    (after as i64 - before as i64) * DELTA_ENTRY_BYTES as i64
}

/// A batch's ids grouped by the row group that holds them, with the program
/// keys' zones (ADR-0734 point 4). The engine owns the shape
/// ([`ZoneGroup`](crate::graph::prop_read::ZoneGroup)); the source answers it.
type GroupZones = ZoneGroup;

/// The row-group column source: the current parts snapshot (each with its own
/// decoded caches), the serving gate the commit feed stamps, and the decoded
/// caches' byte budget.
pub(crate) struct ColumnSource {
    /// The installed parts with their caches, one immutable snapshot. A read
    /// keeps the snapshot it started with — its tables and caches are one
    /// object — and the seal installs a fresh snapshot in one write-lock
    /// assignment, so no reader can pair a rewritten table with a stale
    /// decode or a stale id list (ADR-0734 point 6).
    parts: RwLock<Arc<Parts>>,
    /// Every promoted key any part carries, one entry per distinct name —
    /// the set the readers merge with the residual compact record
    /// (ADR-0734 point 7). Per-(part, key) presence stays `carries`'s
    /// answer; this is only the union of names. A loader staged part by part
    /// grows it.
    keys: RwLock<Vec<Arc<str>>>,
    budget: u64,
    /// The base snapshot this source answers FROM — the checkpoint's commit
    /// timestamp at attach (ADR-0734 point 6). A read below it predates the
    /// source's rows, so the source declines.
    base_ts: u64,
    /// The delta: the ids a commit wrote or deleted since the base was
    /// last sealed, each stamped with the commit timestamp that marked it
    /// (ADR-0734 point 6). Such an id answers from the compact or live
    /// tier, never from the base columns, and a row group holding one is
    /// never zone-skipped or zone-folded. Appended once per commit inside
    /// the publication close, before the commit timestamp becomes visible;
    /// an aborted write never reaches it. The stamp is what lets a seal
    /// drop exactly the entries it folded: an id a later commit re-marked
    /// carries a newer stamp and stays in the delta.
    dirty: RwLock<Arc<HashMap<NodeId, u64>>>,
    /// Whether any commit has marked an id: the one fact the read fast paths
    /// load while the delta is empty, so an unchanged store pays no lock.
    dirty_present: AtomicBool,
    /// The retained bytes the delta map and a sealed part added or removed
    /// since the last drain. A snapshot's own cache growth is noted on its
    /// [`Parts`]; both are taken together in [`Self::take_pending_charge`], so
    /// concurrent callers drain disjoint sums and the charge never takes the
    /// racy before/after diff of two threads' interleaved inserts.
    pending_charge: AtomicI64,
}

/// One immutable set of parts with the decoded caches that belong to exactly
/// those tables: a seal installs a whole new `Parts`, so a reader that took
/// the old one keeps its own tables *and* caches and the two can never mix
/// across the swap (ADR-0734 point 6).
struct Parts {
    tables: Vec<Option<Arc<RowGroupTable>>>,
    cache: Mutex<Cache<CacheKey, Column>>,
    /// The zone vectors, one per `(part, key)`: the file's whole statistics
    /// table decoded once, so every group's zone lookup reads the vector
    /// instead of re-decoding it.
    zones: Mutex<Cache<(usize, String), Vec<GroupZone>>>,
    /// The ascending id lists, one per `(part, group)`: decoded once for the
    /// batched read's per-id binary search.
    group_ids: Mutex<Cache<(usize, usize), Vec<i64>>>,
    /// The retained bytes this snapshot's caches grew or shrank since the
    /// last drain, as one running sum: a reader and a concurrent seal drain
    /// disjoint sums, so the memory charge never races the recount oracle.
    pending_charge: AtomicI64,
}

impl Parts {
    /// A snapshot with empty caches over `tables`.
    fn of(tables: Vec<Option<Arc<RowGroupTable>>>) -> Parts {
        Parts {
            tables,
            cache: Mutex::new(Cache::default()),
            zones: Mutex::new(Cache::default()),
            group_ids: Mutex::new(Cache::default()),
            pending_charge: AtomicI64::new(0),
        }
    }

    /// Note a change to this snapshot's cache bytes for the next drain.
    fn note_retained(&self, delta: i64) {
        if delta != 0 {
            self.pending_charge
                .fetch_add(delta, AtomicOrdering::Relaxed);
        }
    }

    /// Every cache's resident bytes: the group columns, the zone vectors and
    /// the group id lists.
    fn decoded_bytes(&self) -> u64 {
        let cache = self.cache.lock().unwrap().bytes;
        let zones = self.zones.lock().unwrap().bytes;
        let group_ids = self.group_ids.lock().unwrap().bytes;
        cache.saturating_add(zones).saturating_add(group_ids)
    }
}

// The test-side decode tallies: how many times a zone table and a group id
// column were read from the file. The zone-cache test proves each is decoded
// once across repeated batches (ADR-0734 point 4).
#[cfg(test)]
thread_local! {
    static ZONE_DECODES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static GROUP_ID_DECODES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// One streamed group's transient bytes (its ids and decoded columns),
    /// high-water marked: the streaming build test reads it to show the
    /// builder holds one group whatever the row-group count.
    static STREAM_PEAK: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// `id -> (part, group)` resolutions: the chunk constructor's one-walk
    /// shape versus the old read-then-zone second pass.
    static ID_WALKS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Cells scattered into `Option<Value>` by the point-batch read — the
    /// typed -> `Value` round trip the chunk constructor's typed gather does
    /// not take.
    static BOXED_CELLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Promoted columns a streamed build decoded: one per requested key per
    /// group, never every promoted column.
    static STREAM_KEY_DECODES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Take (and clear) the zone-table decode tally.
#[cfg(test)]
pub(super) fn take_zone_decodes() -> u64 {
    ZONE_DECODES.with(|decodes| decodes.replace(0))
}

/// Take (and clear) the streamed-group transient-bytes high-water mark.
#[cfg(test)]
pub(super) fn take_stream_peak() -> u64 {
    STREAM_PEAK.with(|peak| peak.replace(0))
}

#[cfg(test)]
fn note_stream_peak(bytes: u64) {
    STREAM_PEAK.with(|peak| peak.set(peak.get().max(bytes)));
}

/// Take (and clear) the group id column decode tally.
#[cfg(test)]
pub(super) fn take_group_id_decodes() -> u64 {
    GROUP_ID_DECODES.with(|decodes| decodes.replace(0))
}

/// Take (and clear) the `id -> (part, group)` walk tally.
#[cfg(test)]
pub(super) fn take_id_walks() -> u64 {
    ID_WALKS.with(|walks| walks.replace(0))
}

/// Take (and clear) the boxed-cell tally.
#[cfg(test)]
pub(super) fn take_boxed_cells() -> u64 {
    BOXED_CELLS.with(|cells| cells.replace(0))
}

/// Take (and clear) the streamed promoted-column decode tally.
#[cfg(test)]
pub(super) fn take_stream_key_decodes() -> u64 {
    STREAM_KEY_DECODES.with(|decodes| decodes.replace(0))
}

#[cfg(test)]
fn note_zone_decode() {
    ZONE_DECODES.with(|decodes| decodes.set(decodes.get() + 1));
}

#[cfg(test)]
fn note_group_id_decode() {
    GROUP_ID_DECODES.with(|decodes| decodes.set(decodes.get() + 1));
}

#[cfg(test)]
fn note_boxed_cell() {
    BOXED_CELLS.with(|cells| cells.set(cells.get() + 1));
}

#[cfg(test)]
fn note_id_walk() {
    ID_WALKS.with(|walks| walks.set(walks.get() + 1));
}

#[cfg(test)]
fn note_stream_key_decode() {
    STREAM_KEY_DECODES.with(|decodes| decodes.set(decodes.get() + 1));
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
    /// A source over `tables` (one per part, any order) with a decoded-group
    /// cache of at most `budget` bytes, answering from the snapshot stamped
    /// `base_ts`. The cache is empty and no id is dirty until a read decodes
    /// a group and a commit marks one.
    pub(super) fn new(tables: Vec<RowGroupTable>, budget: u64, base_ts: u64) -> ColumnSource {
        let mut keys: Vec<Arc<str>> = Vec::new();
        for table in &tables {
            for name in table.column_names() {
                if !keys.iter().any(|key| &**key == name) {
                    keys.push(Arc::from(name));
                }
            }
        }
        let tables = tables
            .into_iter()
            .map(|table| Some(Arc::new(table)))
            .collect();
        ColumnSource {
            parts: RwLock::new(Arc::new(Parts::of(tables))),
            keys: RwLock::new(keys),
            budget,
            base_ts,
            dirty: RwLock::new(Arc::new(HashMap::new())),
            dirty_present: AtomicBool::new(false),
            pending_charge: AtomicI64::new(0),
        }
    }

    /// The snapshot stamp this source answers from — the checkpoint's commit
    /// timestamp at attach.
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
        let keys = tables
            .iter()
            .flatten()
            .flat_map(|table| table.column_names())
            .collect::<Vec<&str>>();
        {
            let mut known = self.keys.write().unwrap();
            for name in keys {
                if !known.iter().any(|key| &**key == name) {
                    known.push(Arc::from(name));
                }
            }
            drop(known);
        }
        *guard = Arc::new(Parts::of(tables));
        drop(guard);
        self.note_retained(added as i64);
    }

    /// The current parts snapshot — one `Arc`, so a read sees one base
    /// (tables and caches together) whatever a concurrent seal swaps in.
    fn snapshot(&self) -> Arc<Parts> {
        self.parts.read().unwrap().clone()
    }

    /// Take the retained-bytes change since the last drain: the current
    /// snapshot's cache growth beside the delta map's and the seal's own
    /// adjustments. Each mutation noted its exact delta, so concurrent
    /// callers take disjoint shares and every byte is charged once.
    pub(crate) fn take_pending_charge(&self) -> i64 {
        let caches = self
            .snapshot()
            .pending_charge
            .swap(0, AtomicOrdering::Relaxed);
        let maps = self.pending_charge.swap(0, AtomicOrdering::Relaxed);
        caches.saturating_add(maps)
    }

    /// Note a change to the source-level retained bytes — the delta map and a
    /// sealed part's swap — for the next drain.
    fn note_retained(&self, delta: i64) {
        if delta != 0 {
            self.pending_charge
                .fetch_add(delta, AtomicOrdering::Relaxed);
        }
    }

    /// Feed the ids a commit wrote or deleted since attach — the publication
    /// close's serving-gate update (ADR-0734 point 6): the commit's rows
    /// arrive after their versions are visible in the compact records, and
    /// before the new commit timestamp becomes visible to readers, so a
    /// reader that resolves the new timestamp finds the ids already marked.
    /// An aborted write never reaches here.
    pub(crate) fn commit_dirty(&self, ts: u64, ids: &[NodeId]) {
        if ids.is_empty() {
            return;
        }
        let mut guard = self.dirty.write().unwrap();
        let before = guard.len();
        let map = Arc::make_mut(&mut *guard);
        for &id in ids {
            map.insert(id, ts);
        }
        let after = map.len();
        self.dirty_present.store(true, AtomicOrdering::Release);
        drop(guard);
        self.note_retained(entry_delta(before, after));
    }

    /// The delta's entries — each changed id with the commit timestamp that
    /// marked it — or empty when no commit changed a row since the base was
    /// last sealed. One relaxed-path load while none has, else one read
    /// lock and one `Arc` clone (the read never locks twice).
    pub(super) fn delta(&self) -> Vec<(NodeId, u64)> {
        if !self.dirty_present.load(AtomicOrdering::Acquire) {
            return Vec::new();
        }
        let dirty = self.dirty.read().unwrap().clone();
        dirty.iter().map(|(&id, &ts)| (id, ts)).collect()
    }

    /// The delta's resident bytes: one id plus its stamp per entry — the
    /// term a sustained-write seal keeps bounded.
    pub(super) fn delta_bytes(&self) -> u64 {
        if !self.dirty_present.load(AtomicOrdering::Acquire) {
            return 0;
        }
        (self.dirty.read().unwrap().len() as u64).saturating_mul(DELTA_ENTRY_BYTES)
    }

    /// The delta's entry count.
    pub(super) fn delta_rows(&self) -> usize {
        if !self.dirty_present.load(AtomicOrdering::Acquire) {
            return 0;
        }
        self.dirty.read().unwrap().len()
    }

    /// Drop the entries of the rows a seal folded into the base: an entry a
    /// concurrent commit re-stamped keeps its newer stamp and stays — the
    /// base row it was folded with is older than that commit.
    pub(super) fn clear_delta(&self, sealed: &[(NodeId, u64)]) {
        if sealed.is_empty() {
            return;
        }
        let mut guard = self.dirty.write().unwrap();
        let before = guard.len();
        let map = Arc::make_mut(&mut *guard);
        for &(id, stamp) in sealed {
            if map.get(&id) == Some(&stamp) {
                map.remove(&id);
            }
        }
        let after = map.len();
        self.dirty_present
            .store(!map.is_empty(), AtomicOrdering::Release);
        drop(guard);
        self.note_retained(entry_delta(before, after));
    }

    /// Fold one part's committed delta rows into a rewritten part and swap
    /// it in (ADR-0734 point 6): the part's own groups are read, each
    /// patched row replaced by its committed cells (or dropped), and the
    /// rewritten table installed as one [`Parts`] snapshot — a concurrent
    /// reader keeps the base it started with, caches included. A part left
    /// with no rows keeps its slot but answers nothing; the snapshot's fresh
    /// caches are the swap's invalidation, so no stale decode or id list can
    /// outlive the table it was decoded from.
    pub(super) fn seal_part(&self, part: usize, patches: &HashMap<NodeId, RowPatch>) -> Result<()> {
        let current = self.snapshot();
        let rewritten = part_table(&current.tables, part)?.rewrite(patches)?;
        let mut guard = self.parts.write().unwrap();
        let mut tables = guard.tables.clone();
        tables[part] = rewritten.map(Arc::new);
        // The swap changes the retained total: the compressed chunks grow by
        // the rewritten part, and the old snapshot's decode caches leave with
        // it. Note those exact deltas so the charge tracks `structure_bytes`;
        // whatever cache growth the old snapshot had not yet drained is
        // charged first, so the drop never subtracts bytes never counted.
        let before_compressed: u64 = current
            .tables
            .iter()
            .flatten()
            .map(|t| t.file_bytes())
            .sum();
        let after_compressed: u64 = tables.iter().flatten().map(|t| t.file_bytes()).sum();
        let stale = current.pending_charge.swap(0, AtomicOrdering::Relaxed);
        let dropped_caches = current.decoded_bytes();
        *guard = Arc::new(Parts::of(tables));
        drop(guard);
        self.pending_charge
            .fetch_add(stale, AtomicOrdering::Relaxed);
        self.note_retained(
            after_compressed as i64 - before_compressed as i64 - dropped_caches as i64,
        );
        Ok(())
    }

    /// Whether the source may answer every id at `ts` — the scan column's and
    /// the aggregate fold's whole-batch serving check: a read below the base
    /// snapshot, or any id a commit changed since attach, declines the batch.
    pub(super) fn serves_batch(&self, ts: u64, ids: &[NodeId]) -> bool {
        if ts < self.base_ts {
            return false;
        }
        if !self.dirty_present.load(AtomicOrdering::Acquire) {
            return true;
        }
        let dirty = self.dirty.read().unwrap();
        !ids.iter().any(|id| dirty.contains_key(id))
    }

    /// The positions in `ids` the source may no longer answer at `ts` — a
    /// read below the base snapshot declines every position; otherwise the
    /// ids a commit changed since attach. The batched read hands exactly
    /// these to the compact or live tier.
    pub(super) fn unserved(&self, ts: u64, ids: &[NodeId]) -> Vec<usize> {
        if ts < self.base_ts {
            return (0..ids.len()).collect();
        }
        if !self.dirty_present.load(AtomicOrdering::Acquire) {
            return Vec::new();
        }
        let dirty = self.dirty.read().unwrap();
        ids.iter()
            .enumerate()
            .filter(|&(_, id)| dirty.contains_key(id))
            .map(|(index, _)| index)
            .collect()
    }

    /// How many parts the source holds.
    pub(super) fn parts(&self) -> usize {
        self.snapshot().tables.len()
    }

    /// The part's promoted columns, in the part's write order.
    pub(super) fn part_columns(&self, part: usize) -> Vec<(String, PromotedKind)> {
        self.snapshot()
            .tables
            .get(part)
            .and_then(|table| table.as_ref())
            .map(|table| table.columns().to_vec())
            .unwrap_or_default()
    }

    /// The part holding `id`'s row group — the id's part for a source-wide
    /// key-promotion question.
    pub(super) fn part_of(&self, id: NodeId) -> Option<usize> {
        self.group_of(id).map(|(part, _)| part)
    }

    /// One part's row groups — each group's id range and row count.
    #[cfg(test)]
    pub(super) fn groups(&self, part: usize) -> Option<Vec<GroupMeta>> {
        self.snapshot()
            .tables
            .get(part)
            .and_then(|table| table.as_ref())
            .map(|table| table.groups().to_vec())
    }

    /// Stream every part's row groups (ADR-0734 point 8's builder view):
    /// each group's ascending ids and served rows beside the requested
    /// promoted columns, decoded for the group alone and dropped after the
    /// visit. Only `keys` is decoded — a single-key index build reads that
    /// key's column, never every promoted column of the part. No group enters
    /// the cache, so a whole-population builder holds one group at a time
    /// whatever the row-group count. The parts come from one snapshot, so a
    /// concurrent seal never mixes two bases under the visitor; the rows a
    /// commit changed since attach (or a read below the base snapshot) are
    /// marked unserved.
    pub(super) fn stream_rows(
        &self,
        ts: u64,
        keys: &[&str],
        visit: &mut dyn FnMut(&ColumnGroup<'_>) -> Result<()>,
    ) -> Result<()> {
        let parts = self.snapshot();
        let frozen = self.delta_snapshot();
        for (part, table) in parts.tables.iter().enumerate() {
            let Some(table) = table else { continue };
            // The part's requested columns, in its write order: a key the
            // part leaves residual has no column here, as it has none on disk.
            let names: Vec<String> = table
                .column_names()
                .filter(|name| keys.contains(name))
                .map(str::to_owned)
                .collect();
            // One zone vector per requested key, decoded transiently for the
            // part (never entering the snapshot's metadata cache).
            let zones: Vec<Option<Vec<GroupZone>>> = names
                .iter()
                .map(|name| match table.column_kind(name) {
                    Some(_) => table.group_stats(name).map(Some),
                    None => Ok(None),
                })
                .collect::<Result<Vec<_>>>()?;
            for (group, _) in table.groups().iter().enumerate() {
                let ids = table.group_ids(group)?;
                let mut columns = Vec::with_capacity(names.len());
                for (name, zones) in names.iter().zip(&zones) {
                    let Some(kind) = table.column_kind(name) else {
                        continue;
                    };
                    let zone = zones
                        .as_ref()
                        .and_then(|zones| zones.get(group))
                        .ok_or_else(|| {
                            Error::storage(format!("row group {group} of {name:?} has no zone"))
                        })?;
                    let values = table.read_group(name, group)?;
                    #[cfg(test)]
                    note_stream_key_decode();
                    columns.push((name.clone(), build_column(kind, &values, zone)?));
                }
                let served: Vec<bool> = ids
                    .iter()
                    .map(|id| ts >= self.base_ts && !frozen.contains_key(id))
                    .collect();
                #[cfg(test)]
                note_stream_peak(caches::stream_bytes(&ids, &columns));
                visit(&ColumnGroup::new(part, &ids, &columns, &served))?;
            }
        }
        Ok(())
    }

    /// One read's view of the delta: the dirty map when any commit marked an
    /// id, else empty.
    fn delta_snapshot(&self) -> Arc<HashMap<NodeId, u64>> {
        if !self.dirty_present.load(AtomicOrdering::Acquire) {
            return Arc::new(HashMap::new());
        }
        self.dirty.read().unwrap().clone()
    }

    /// The type `key` is promoted as in `part`, or `None` when the key is
    /// residual in that part. The answer is per (part, key): the same key may
    /// be a different type, or residual, in another part.
    #[cfg(test)]
    pub(super) fn carries(&self, part: usize, key: &str) -> Option<PromotedKind> {
        part_table(&self.snapshot().tables, part)
            .ok()?
            .column_kind(key)
    }

    /// The promoted keys the source carries — the distinct names any part
    /// promotes — and the set a node read merges with its residual compact
    /// record. Empty when every part is residual.
    pub(crate) fn keys(&self) -> Vec<Arc<str>> {
        self.keys.read().unwrap().clone()
    }

    /// Whether any part promotes `key` — the guard that keeps an unpromoted
    /// key's point read off the group lookup.
    pub(super) fn holds_key(&self, key: &str) -> bool {
        self.keys
            .read()
            .unwrap()
            .iter()
            .any(|promoted| &**promoted == key)
    }

    /// One group's zone (min, max, null count) for `key`, read from the
    /// file's statistics — no column data is decoded. `None` when the part
    /// does not carry the key.
    #[cfg(test)]
    pub(super) fn zone(&self, part: usize, key: &str, group: usize) -> Result<Option<GroupZone>> {
        let parts = self.snapshot();
        self.zone_in(&parts, part, key, group)
    }

    /// [`Self::zone`] over one snapshot: the batched paths hold one snapshot
    /// across their zone lookups so a concurrent swap never pairs a new table
    /// with an old id list.
    fn zone_in(
        &self,
        parts: &Parts,
        part: usize,
        key: &str,
        group: usize,
    ) -> Result<Option<GroupZone>> {
        let table = part_table(&parts.tables, part)?;
        if table.column_kind(key).is_none() {
            return Ok(None);
        }
        Ok(self.zone_vector(parts, part, key)?.get(group).cloned())
    }

    /// The part's whole zone vector for `key`, decoded from the file's
    /// statistics once and cached: every group's zone lookup reads this
    /// vector instead of re-decoding the zone table.
    fn zone_vector(&self, parts: &Parts, part: usize, key: &str) -> Result<Arc<Vec<GroupZone>>> {
        let cache_key = (part, key.to_owned());
        if let Some(hit) = parts.zones.lock().unwrap().get(&cache_key) {
            return Ok(hit);
        }
        let zones = Arc::new(part_table(&parts.tables, part)?.group_stats(key)?);
        #[cfg(test)]
        note_zone_decode();
        let size = zone_bytes(&zones);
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
        if let Some(hit) = parts.group_ids.lock().unwrap().get(&cache_key) {
            return Ok(hit);
        }
        let ids = Arc::new(part_table(&parts.tables, part)?.group_ids(group)?);
        #[cfg(test)]
        note_group_id_decode();
        let size = (ids.len() as u64).saturating_mul(std::mem::size_of::<i64>() as u64);
        let mut cache = parts.group_ids.lock().unwrap();
        let before = cache.bytes;
        cache.insert(cache_key, Arc::clone(&ids), size, self.budget);
        let after = cache.bytes;
        drop(cache);
        parts.note_retained(after as i64 - before as i64);
        Ok(ids)
    }

    /// The batch's ids bucketed by the row group that holds them, with the
    /// zones of `keys` for each bucket (ADR-0734 point 4): every touched
    /// group's positions in `ids`, in first-touch order, and one zone per key
    /// read from the file's statistics — no column data is decoded. An id no
    /// part holds collects into one trailing bucket with no zones (never
    /// skipped).
    pub(super) fn zone_groups(&self, ids: &[NodeId], keys: &[&str]) -> Result<Vec<GroupZones>> {
        let parts = self.snapshot();
        let mut order: Vec<(usize, usize)> = Vec::new();
        let mut buckets: BTreeMap<(usize, usize), Vec<usize>> = BTreeMap::new();
        let mut ungrouped: Vec<usize> = Vec::new();
        for (index, &id) in ids.iter().enumerate() {
            match group_in(&parts.tables, id) {
                Some(group) => {
                    if !buckets.contains_key(&group) {
                        order.push(group);
                    }
                    buckets.entry(group).or_default().push(index);
                }
                None => ungrouped.push(index),
            }
        }
        let mut out = Vec::with_capacity(order.len() + usize::from(!ungrouped.is_empty()));
        for group in order {
            let (part, index) = group;
            let mut zones = Vec::with_capacity(keys.len());
            for key in keys {
                zones.push(
                    self.zone_in(&parts, part, key, index)?
                        .map(|zone| ColumnZone::from_stats(zone.null_count, zone.min, zone.max)),
                );
            }
            let rows = parts
                .tables
                .get(part)
                .and_then(|table| table.as_ref())
                .and_then(|table| table.groups().get(index).copied())
                .map_or(0, |meta| meta.rows);
            out.push(GroupZones {
                indices: buckets
                    .remove(&group)
                    .expect("a bucket exists for every ordered group"),
                zones,
                rows,
            });
        }
        if !ungrouped.is_empty() {
            out.push(GroupZones {
                rows: ungrouped.len(),
                indices: ungrouped,
                zones: vec![None; keys.len()],
            });
        }
        Ok(out)
    }

    /// One group's decoded typed column for `key`, zone seeded from the
    /// file's statistics, served from the bounded cache when a prior read
    /// decoded the same `(part, key, group)`. `None` when the part does not
    /// carry the key.
    pub(super) fn column(
        &self,
        part: usize,
        key: &str,
        group: usize,
    ) -> Result<Option<Arc<Column>>> {
        let parts = self.snapshot();
        self.column_in(&parts, part, key, group)
    }

    /// [`Self::column`] over one snapshot: the decode and the cache insert
    /// read and write the same snapshot, so a swapped-in table can never be
    /// paired with a decode or an id list from the table it replaced.
    fn column_in(
        &self,
        parts: &Parts,
        part: usize,
        key: &str,
        group: usize,
    ) -> Result<Option<Arc<Column>>> {
        let Some(kind) = part_table(&parts.tables, part)?.column_kind(key) else {
            return Ok(None);
        };
        let cache_key: CacheKey = (part, key.to_owned(), group);
        if let Some(hit) = parts.cache.lock().unwrap().get(&cache_key) {
            return Ok(Some(hit));
        }
        #[cfg(test)]
        point_read::note_point_group_decode();
        let values = part_table(&parts.tables, part)?.read_group(key, group)?;
        let Some(zone) = self.zone_in(parts, part, key, group)? else {
            return Err(Error::storage(format!(
                "row group {group} of {key:?} has no zone in part {part}"
            )));
        };
        let column = Arc::new(build_column(kind, &values, &zone)?);
        let size = column_bytes(&column);
        let mut cache = parts.cache.lock().unwrap();
        let before = cache.bytes;
        cache.insert(cache_key, Arc::clone(&column), size, self.budget);
        let after = cache.bytes;
        drop(cache);
        parts.note_retained(after as i64 - before as i64);
        Ok(Some(column))
    }

    /// The source's retained bytes: the parts' compressed chunks, every
    /// decoded cache, and the delta — the charge `Graph::structure_bytes`
    /// folds in.
    pub(crate) fn structure_bytes(&self) -> u64 {
        let parts = self.snapshot();
        let compressed: u64 = parts
            .tables
            .iter()
            .flatten()
            .map(|table| table.file_bytes())
            .sum();
        compressed
            .saturating_add(parts.decoded_bytes())
            .saturating_add(self.delta_bytes())
    }

    /// Every decoded cache's resident bytes: the group columns, the zone
    /// vectors and the group id lists. The memory charge counts this term, so
    /// a metadata decode is charged like a group decode.
    #[cfg(test)]
    pub(super) fn decoded_bytes(&self) -> u64 {
        self.snapshot().decoded_bytes()
    }

    /// The decoded group columns' resident bytes.
    #[cfg(test)]
    pub(super) fn cache_bytes(&self) -> u64 {
        self.snapshot().cache.lock().unwrap().bytes
    }

    /// The cached zone vectors' resident bytes.
    #[cfg(test)]
    pub(super) fn zone_cache_bytes(&self) -> u64 {
        self.snapshot().zones.lock().unwrap().bytes
    }

    /// The cached group id lists' resident bytes.
    #[cfg(test)]
    pub(super) fn group_id_cache_bytes(&self) -> u64 {
        self.snapshot().group_ids.lock().unwrap().bytes
    }

    /// The byte budget each decoded cache is bounded by.
    #[cfg(test)]
    pub(super) fn budget(&self) -> u64 {
        self.budget
    }

    /// The group-aware batched read (ADR-0734 point 3): scatter `key`'s value
    /// for each id into `out[i]`, whatever the id order or repeats. Ids are
    /// grouped by row group, each touched `(group, key)` decoded once (through
    /// the cache), and every id's row found by a binary search of its group's
    /// once-decoded id list. The returned indices are the ids the source
    /// cannot answer — an id no part holds, a gap inside a group's lane, or a
    /// part where `key` is residual — so the caller falls back to the compact
    /// records for exactly those.
    pub(super) fn read_into(
        &self,
        ids: &[NodeId],
        key: &str,
        out: &mut [Option<Value>],
    ) -> Result<Vec<usize>> {
        let parts = self.snapshot();
        self.read_into_in(&parts, ids, key, out)
    }

    /// [`Self::read_into`] over one snapshot: one locate, decode and id-list
    /// pass over the same tables, so a concurrent seal cannot pair a new id
    /// list with an old column (or the reverse).
    fn read_into_in(
        &self,
        parts: &Parts,
        ids: &[NodeId],
        key: &str,
        out: &mut [Option<Value>],
    ) -> Result<Vec<usize>> {
        assert_eq!(
            ids.len(),
            out.len(),
            "ids and out lengths must match for the columnar read"
        );
        out.fill(None);
        let mut buckets: BTreeMap<(usize, usize), Vec<(usize, NodeId)>> = BTreeMap::new();
        let mut uncovered = Vec::new();
        for (index, &id) in ids.iter().enumerate() {
            match group_in(&parts.tables, id) {
                Some((part, group))
                    if parts
                        .tables
                        .get(part)
                        .and_then(|table| table.as_ref())
                        .is_some_and(|table| table.column_kind(key).is_some()) =>
                {
                    buckets.entry((part, group)).or_default().push((index, id));
                }
                _ => uncovered.push(index),
            }
        }
        for ((part, group), members) in &buckets {
            let column = self.column_in(parts, *part, key, *group)?.ok_or_else(|| {
                Error::storage(format!(
                    "column source carries {key:?} in part {part} but decoded no column"
                ))
            })?;
            let group_ids = self.group_id_list(parts, *part, *group)?;
            for (index, id) in members {
                match group_ids.binary_search(id) {
                    Ok(row) => {
                        #[cfg(test)]
                        note_boxed_cell();
                        out[*index] = present(column.value_at(row));
                    }
                    Err(_) => uncovered.push(*index),
                }
            }
        }
        uncovered.sort_unstable();
        Ok(uncovered)
    }

    /// The `(part, group)` whose id lane holds `id`: a binary search of each
    /// part's group id ranges, latest part first (an overlap between parts
    /// resolves to the later row, as restore does). A gap inside the lane
    /// still names its group here — the row lookup settles presence.
    fn group_of(&self, id: NodeId) -> Option<(usize, usize)> {
        group_in(&self.snapshot().tables, id)
    }
}

/// The `(part, group)` whose id lane holds `id` over one snapshot.
fn group_in(tables: &[Option<Arc<RowGroupTable>>], id: NodeId) -> Option<(usize, usize)> {
    #[cfg(test)]
    note_id_walk();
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

/// One part of an `Arc` snapshot, or the typed out-of-range error.
fn part_table(tables: &[Option<Arc<RowGroupTable>>], part: usize) -> Result<&RowGroupTable> {
    tables
        .get(part)
        .and_then(|table| table.as_deref())
        .ok_or_else(|| Error::storage(format!("column source part {part} is gone")))
}

/// The point read (ADR-0734's point-read item): the row-addressed decode and
/// its test tallies.
mod point_read;

#[cfg(test)]
mod columnar_agg_tests;
#[cfg(test)]
mod point_read_tests;
#[cfg(test)]
mod serving_gate_tests;
// The source's test helpers are shared with the sibling reader suite.
#[cfg(test)]
pub(super) mod tests;
