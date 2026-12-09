//! The column source's bounded decode caches (ADR-0734 points 4 and 9): one
//! generic byte-bounded LRU serves the decoded group columns, the `(part,
//! key)` zone vectors and the `(part, group)` id lists alike. Each entry
//! carries the bytes it was charged, so a replace or an eviction subtracts
//! exactly what it added and every cache is bounded by the source's byte
//! budget.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use relate_core::Value;

use crate::exec::chunk::{Column, ColumnData};

/// One decoded group is cached under its `(part, key, group)`.
pub(super) type CacheKey = (usize, String, usize);

/// The one byte-bounded LRU a decoded column, zone vector or group id list is
/// retained in. A hit refreshes the entry's LRU position; an insert evicts the
/// oldest entries until the byte budget fits, and the entry's own size is
/// what a replace or an eviction gives back, so the resident total can never
/// drift from what was charged.
pub(super) struct Cache<K, V> {
    entries: HashMap<K, (Arc<V>, u64)>,
    order: VecDeque<K>,
    pub(super) bytes: u64,
}

impl<K, V> Default for Cache<K, V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
        }
    }
}

impl<K: Eq + std::hash::Hash + Clone, V> Cache<K, V> {
    /// A hit, refreshing the entry's LRU position.
    pub(super) fn get(&mut self, key: &K) -> Option<Arc<V>> {
        let value = Arc::clone(&self.entries.get(key)?.0);
        if let Some(position) = self.order.iter().position(|queued| queued == key) {
            self.order.remove(position);
        }
        self.order.push_back(key.clone());
        Some(value)
    }

    /// Cache a freshly decoded value. An entry larger than the whole budget
    /// is served but never retained (the caller holds it), so the resident
    /// bytes can never pass the budget; otherwise the oldest entries are
    /// evicted until it fits.
    pub(super) fn insert(&mut self, key: K, value: Arc<V>, size: u64, budget: u64) {
        if size > budget {
            return;
        }
        if let Some((_, previous)) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(previous);
            if let Some(position) = self.order.iter().position(|queued| queued == &key) {
                self.order.remove(position);
            }
        }
        while self.bytes.saturating_add(size) > budget {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some((_, previous)) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(previous);
            }
        }
        self.entries.insert(key.clone(), (value, size));
        self.order.push_back(key);
        self.bytes = self.bytes.saturating_add(size);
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

/// One streamed group's transient heap: its id vector plus its decoded
/// columns. The streaming build test's high-water mark is counted in these.
#[cfg(test)]
pub(super) fn stream_bytes(ids: &[i64], columns: &[(String, Column)]) -> u64 {
    let ids_bytes = (ids.len() as u64).saturating_mul(std::mem::size_of::<i64>() as u64);
    columns.iter().fold(ids_bytes, |bytes, (_, column)| {
        bytes.saturating_add(column_bytes(column))
    })
}
