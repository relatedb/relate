//! The per-`(part, column, group)` decoded block reader (ADR-1065's
//! synchronous cold read): a point, whole-node or span read decodes the
//! chunk's serialized array once and caches it, so a repeat read of the same
//! row group probes the decoded array instead of re-parsing its flatbuffer and
//! statistics. The reader is charged to the retained-bytes counter like every
//! other decoded cache. Split from the parent beside the point and batch reads
//! it serves.

use std::sync::Arc;

use super::caches::{leaf_bytes, LeafKey};
use super::{ColumnSource, Parts};

impl ColumnSource {
    /// Retain a decoded block reader and charge its bytes — the one insert the
    /// typed group decode's block source shares.
    pub(super) fn cache_leaf(
        &self,
        parts: &Parts,
        cache_key: LeafKey,
        array: vortex::array::ArrayRef,
    ) {
        let size = leaf_bytes(&array);
        self.note_cache_lock();
        let mut cache = parts.leaves.lock().unwrap();
        let before = cache.bytes;
        let evicted = cache.insert(cache_key, Arc::new(array), size, &parts.budget);
        let after = cache.bytes;
        drop(cache);
        self.leaf_evictions
            .fetch_add(evicted, std::sync::atomic::Ordering::Relaxed);
        parts.note_retained(after as i64 - before as i64);
    }
}
