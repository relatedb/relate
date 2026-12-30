//! The column source's bounded decode caches (ADR-1065 points 4 and 9): one
//! generic byte-bounded cache serves the decoded group columns (and the
//! per-group label lists), the `(part, kid)` zone vectors, the `(part,
//! group)` id lists and the decoded block readers alike. Every key is an
//! integer tuple — a part, a group, and the interned key id where there is
//! one — so a batch read hashes no key string. Each entry
//! carries the bytes it was charged, so a replace or an eviction subtracts
//! exactly what it added.
//!
//! Every cache draws from ONE [`DecodeBudget`] (ADR-1065 point 9): the five
//! caches share a single byte limit charged as one resident total, so the
//! store's decoded footprint can never exceed it however many caches hold
//! groups. The ADR-1010 off switch [`shared_budget`] restores the prior
//! behaviour — each cache independently bounded by the whole limit.
//!
//! Eviction is O(1) hash eviction: a FIFO eviction log beside the entry map,
//! each log slot popping at most once and a stale slot (a superseded insert of
//! the same key) skipped by its generation.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use relate_core::Value;

use crate::exec::chunk::{Column, ColumnData};

/// The store's decoded-cache budget (ADR-1065 point 9): ONE byte limit every
/// decoded cache draws from, charged as one resident total. An insert sees the
/// bytes the other caches already hold and gives this cache the remainder, so
/// the caches' summed bytes can never pass the limit; an entry larger than the
/// remainder is served transiently and never retained.
pub(super) struct DecodeBudget {
    limit: u64,
    /// Every cache's resident bytes, mutated only while a cache's own lock is
    /// held, so the inner mutex's order against the cache locks is fixed (a
    /// cache lock is always taken first) and no cycle forms.
    resident: Mutex<u64>,
}

impl DecodeBudget {
    /// A budget of `limit` bytes over every cache.
    pub(super) fn new(limit: u64) -> DecodeBudget {
        DecodeBudget {
            limit,
            resident: Mutex::new(0),
        }
    }

    /// Every cache's resident bytes.
    pub(super) fn resident(&self) -> u64 {
        *self.resident.lock().unwrap()
    }
}

/// Whether the decoded caches share ONE budget (the default) or each carry the
/// whole limit — the ADR-1010 off switch that restores the prior
/// independent-cache behaviour. Flipped only by the `test-hooks` setter; true
/// in every shipped build.
pub(super) fn shared_budget() -> bool {
    #[cfg(feature = "test-hooks")]
    {
        super::super::shared_decode_budget()
    }
    #[cfg(not(feature = "test-hooks"))]
    {
        true
    }
}

/// One decoded group is cached under its `(part, group, kid)` — the group and
/// the interned key id, never a key name.
pub(super) type CacheKey = (usize, usize, u32);

/// One zone vector is cached under its `(part, kid)`.
pub(super) type ZoneKey = (usize, u32);

/// One decoded block reader is cached under its `(part, column, group)` — the
/// column by its position in the part, so a read hashes no key string.
pub(super) type LeafKey = (usize, usize, usize);

/// One decoded label-list column is cached under its `(part, group)` — the
/// label list is a part-wide column, not an interned key, so it has no kid.
pub(super) type LabelKey = (usize, usize);

/// The one byte-bounded cache a decoded column, zone vector or group id list
/// is retained in. An insert evicts the oldest entries until the shared byte
/// budget fits, and the entry's own size is what a replace or an eviction
/// gives back, so the resident total can never drift from what was charged. A
/// hit is O(1) and does not reorder: eviction is FIFO over the insertion log,
/// and a group decoded for a batch is read many times before the budget turns
/// it over.
pub(super) struct Cache<K, V> {
    entries: HashMap<K, (Arc<V>, u64, u64)>,
    /// The eviction log: `(key, generation at insert)`, popped oldest-first.
    order: VecDeque<(K, u64)>,
    /// The generation counter the log slots carry: a re-insert of a live key
    /// bumps it, so the key's stale log slot is skipped instead of evicting
    /// the fresh entry.
    seq: u64,
    pub(super) bytes: u64,
}

impl<K, V> Default for Cache<K, V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            seq: 0,
            bytes: 0,
        }
    }
}

impl<K: Eq + std::hash::Hash + Clone, V> Cache<K, V> {
    /// A hit — O(1), the entry's live bytes unchanged.
    pub(super) fn get(&mut self, key: &K) -> Option<Arc<V>> {
        self.entries.get(key).map(|(value, _, _)| Arc::clone(value))
    }

    /// Whether the entry is retained — an insert past the allowance serves the
    /// value transiently and retains nothing, so the one-representation sweep
    /// only drops the other copy when this one actually landed.
    pub(super) fn contains(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    /// Cache a freshly decoded value. The bytes this cache may hold are the
    /// budget's remainder after the other caches' resident bytes; an entry
    /// larger than that remainder is served but never retained (the caller
    /// holds it), so the summed resident bytes can never pass the shared
    /// budget. Otherwise the oldest entries are evicted until it fits. Each
    /// eviction is one hash-map remove; a log slot whose generation the live
    /// entry has superseded is skipped. Returns how many live entries the
    /// insert evicted.
    pub(super) fn insert(
        &mut self,
        key: K,
        value: Arc<V>,
        size: u64,
        budget: &DecodeBudget,
    ) -> u64 {
        let mut resident = budget.resident.lock().unwrap();
        // One shared budget: the other caches' bytes come off the limit first.
        // The off switch gives each cache the whole limit (the prior
        // independent-cache behaviour).
        let allowance = if shared_budget() {
            budget
                .limit
                .saturating_sub((*resident).saturating_sub(self.bytes))
        } else {
            budget.limit
        };
        if size > allowance {
            return 0;
        }
        let before = self.bytes;
        self.seq += 1;
        let generation = self.seq;
        let mut evicted = 0;
        if let Some((_, previous, _)) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(previous);
        }
        while self.bytes.saturating_add(size) > allowance {
            let Some((oldest, slot_generation)) = self.order.pop_front() else {
                break;
            };
            if let Some((_, previous, entry_generation)) = self.entries.get(&oldest) {
                if *entry_generation == slot_generation {
                    let previous = *previous;
                    self.entries.remove(&oldest);
                    self.bytes = self.bytes.saturating_sub(previous);
                    evicted += 1;
                }
            }
        }
        self.entries.insert(key.clone(), (value, size, generation));
        self.order.push_back((key, generation));
        self.bytes = self.bytes.saturating_add(size);
        // Keep the shared resident total equal to the caches' summed bytes:
        // this cache changed by `after - before`.
        *resident = resident.saturating_sub(before).saturating_add(self.bytes);
        evicted
    }

    /// Drop one live entry, answering the bytes it freed. The stale log slot
    /// is left to be skipped by its missing entry. Used to keep a
    /// `(part, group, column)` in one representation: inserting a typed column
    /// drops the group's block reader for the same column.
    pub(super) fn remove(&mut self, key: &K, budget: &DecodeBudget) -> u64 {
        let Some((_, bytes, _)) = self.entries.remove(key) else {
            return 0;
        };
        self.bytes = self.bytes.saturating_sub(bytes);
        let mut resident = budget.resident.lock().unwrap();
        *resident = resident.saturating_sub(bytes);
        bytes
    }
}

/// A decoded column's retained heap: the struct, the null bitmap's words,
/// and the typed buffer (string bytes included). The cache's budget and
/// charge are counted in these bytes.
pub(super) fn column_bytes(column: &Column) -> u64 {
    let rows = column.len() as u64;
    let mut bytes = std::mem::size_of::<Column>() as u64;
    bytes = bytes.saturating_add(rows.div_ceil(u64::BITS as u64).saturating_mul(8));
    let data = match column.data() {
        ColumnData::Int(ints) => (ints.len() as u64).saturating_mul(8),
        ColumnData::Float(floats) => (floats.len() as u64).saturating_mul(8),
        ColumnData::Bool(bools) => bools.len() as u64,
        ColumnData::Utf8(strings) => strings
            .iter()
            .map(|text| (std::mem::size_of::<Arc<str>>() as u64).saturating_add(text.len() as u64))
            .sum(),
        ColumnData::Value(values) => {
            (values.len() as u64).saturating_mul(std::mem::size_of::<Value>() as u64)
        }
    };
    bytes.saturating_add(data)
}

/// A decoded block reader's retained heap: the array handle plus every buffer
/// it pins. The buffers are views into the sealed file's own bytes (already
/// counted as `file_bytes`), so this is a conservative charge — the cache
/// budget bounds how many readers the source keeps, and the charge tracks it.
pub(super) fn leaf_bytes(array: &vortex::array::ArrayRef) -> u64 {
    (std::mem::size_of::<vortex::array::ArrayRef>() as u64).saturating_add(array.nbytes())
}

/// A zone vector's retained heap: one zone struct per row group plus the
/// string bounds' bytes. The metadata cache's charge is counted in these.
pub(super) fn zone_bytes(zones: &[super::GroupZone]) -> u64 {
    let slots = (zones.len() as u64).saturating_mul(std::mem::size_of::<super::GroupZone>() as u64);
    zones.iter().fold(slots, |bytes, zone| {
        bytes
            .saturating_add(zone_value_bytes(&zone.min))
            .saturating_add(zone_value_bytes(&zone.max))
    })
}

/// A zone bound's retained heap: a string bound's bytes plus the value slot.
fn zone_value_bytes(value: &Option<Value>) -> u64 {
    match value {
        Some(Value::String(text)) => {
            (std::mem::size_of::<Value>() as u64).saturating_add(text.len() as u64)
        }
        Some(_) => std::mem::size_of::<Value>() as u64,
        None => 0,
    }
}
