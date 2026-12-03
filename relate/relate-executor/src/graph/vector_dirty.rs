//! The write-tracking the vector caches share (ADR-0705 matrix, ADR-0424
//! companion): which carriers were written since a cache last reflected
//! them, stamped with the writes' commit timestamps. A cache refreshes only
//! the dirty rows a reader's snapshot can see, and serves a reader only when
//! no such write is still unapplied.
//!
//! Lock order, for both caches: the cache's own lock, then (briefly) this
//! lock. The write hooks take only this lock, while a `nodes` guard may be
//! held, and no path holds it while it takes any other lock.

use std::collections::HashMap;
use std::sync::Mutex;

use relate_core::NodeId;

/// Carrier id → `(oldest, newest)` commit timestamps of the writes to it
/// that its cached row does not reflect yet. Writes arrive in commit order
/// (one writer), so a row refreshed at `ts` reflects every write `<= ts`; a
/// newer write keeps the entry, conservatively narrowed to `ts + 1`.
#[derive(Debug, Default)]
pub(super) struct DirtyWrites(Mutex<HashMap<NodeId, (u64, u64)>>);

impl DirtyWrites {
    /// Whether a write the snapshot `ts` can see is still unapplied.
    pub(super) fn has_pending_at(&self, ts: u64) -> bool {
        self.0
            .lock()
            .expect("vector dirty lock poisoned")
            .values()
            .any(|&(oldest, _)| oldest <= ts)
    }

    /// Remove and return the ids with a write `<= ts`; an id that also has
    /// a newer write stays, narrowed to start at `ts + 1`.
    pub(super) fn take_pending_at(&self, ts: u64) -> Vec<NodeId> {
        let mut dirty = self.0.lock().expect("vector dirty lock poisoned");
        let mut taken = Vec::new();
        dirty.retain(|&id, (oldest, newest)| {
            if *oldest > ts {
                return true;
            }
            taken.push(id);
            if *newest > ts {
                *oldest = ts + 1;
                return true;
            }
            false
        });
        taken
    }

    pub(super) fn note_write(&self, id: NodeId, ts: u64) {
        let mut dirty = self.0.lock().expect("vector dirty lock poisoned");
        let entry = dirty.entry(id).or_insert((ts, ts));
        entry.0 = entry.0.min(ts);
        entry.1 = entry.1.max(ts);
    }
}
