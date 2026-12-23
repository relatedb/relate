//! Lock-free-fast-path FIFO free list and recycling state for reclaimed entity IDs.
//!
//! Pure-create workloads observe `count < REUSE_QUARANTINE` with a single
//! `Relaxed` atomic load and never touch the mutex. When an unpinned delete is
//! reclaimed (at commit time or during checkpoint GC) and carries no sealed
//! adjacency state, its ID enters the back of the queue if it is at or above
//! the snapshot floor. Once at least [`REUSE_QUARANTINE`] IDs are queued,
//! `CREATE` pops from the front (oldest reclaimed ID first), skipping any ID
//! that became live again through WAL replay or replicated apply. This keeps
//! dense `IdVec` spans bounded to `live + REUSE_QUARANTINE` under sustained
//! delete/create churn while avoiding immediate ID reuse in short statement
//! sequences.

use relate_core::atomic64::AtomicI64;
use std::collections::VecDeque;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use relate_core::{NodeId, RelId};

/// Minimum number of reclaimed IDs held before reusing the oldest entry.
const REUSE_QUARANTINE: usize = 32;
/// Fixed per-pool cap so bulk deletes never retain unbounded reclaimed IDs
/// (at most `MAX_FREE_IDS * 8 B` = 2 KiB per pool; surplus IDs are dropped).
const MAX_FREE_IDS: usize = 256;

/// Phantom marker for node ID pools so node and relationship pools cannot be transposed.
#[derive(Debug, Default)]
pub(crate) struct NodePoolKind;

/// Phantom marker for relationship ID pools.
#[derive(Debug, Default)]
pub(crate) struct RelPoolKind;

pub(crate) type NodeFreeIds = FreeIds<NodePoolKind>;
pub(crate) type RelFreeIds = FreeIds<RelPoolKind>;

#[derive(Debug)]
pub(crate) struct FreeIds<K> {
    count: AtomicUsize,
    ids: Mutex<VecDeque<i64>>,
    _kind: PhantomData<K>,
}

impl<K> Default for FreeIds<K> {
    fn default() -> Self {
        Self {
            count: AtomicUsize::new(0),
            ids: Mutex::new(VecDeque::new()),
            _kind: PhantomData,
        }
    }
}

impl<K> FreeIds<K> {
    /// Run `f` under the queue mutex and synchronize the atomic length mirror
    /// unconditionally before releasing the lock.
    #[inline]
    fn with_ids<T>(&self, f: impl FnOnce(&mut VecDeque<i64>) -> T) -> T {
        let mut guard = self.ids.lock().unwrap_or_else(PoisonError::into_inner);
        let out = f(&mut guard);
        self.count.store(guard.len(), Ordering::Relaxed);
        out
    }

    /// Pop the oldest reclaimed ID once the quarantine depth is reached,
    /// discarding any stale ID for which `is_live(id)` is true.
    ///
    /// `is_live` is evaluated after releasing the pool mutex so callers never
    /// establish a lock ordering between the free list and graph shards.
    #[inline]
    pub(crate) fn pop_unless_live(&self, is_live: impl Fn(i64) -> bool) -> Option<i64> {
        loop {
            if self.count.load(Ordering::Relaxed) < REUSE_QUARANTINE {
                return None;
            }
            let candidate = self.with_ids(|ids| {
                (ids.len() >= REUSE_QUARANTINE).then(|| {
                    ids.pop_front()
                        .expect("REUSE_QUARANTINE > 0 proves the queue non-empty")
                })
            });
            match candidate {
                None => return None,
                Some(id) if !is_live(id) => return Some(id),
                Some(_) => {}
            }
        }
    }

    /// Return a reclaimed ID to the back of the pool if under [`MAX_FREE_IDS`].
    #[inline]
    pub(crate) fn push(&self, id: i64) {
        if self.count.load(Ordering::Relaxed) >= MAX_FREE_IDS {
            return;
        }
        self.with_ids(|ids| {
            if ids.len() < MAX_FREE_IDS {
                ids.push_back(id);
            }
        });
    }

    /// Return a batch of uncommitted borrowed IDs (e.g. on transaction rollback).
    pub(crate) fn push_many(&self, ids: impl IntoIterator<Item = i64>) {
        self.with_ids(|queue| {
            let remaining = MAX_FREE_IDS.saturating_sub(queue.len());
            queue.extend(ids.into_iter().take(remaining));
        });
    }

    /// Drop any queued ID below `floor` once a snapshot floor advances.
    pub(crate) fn retain_from(&self, floor: i64) {
        if self.count.load(Ordering::Relaxed) == 0 {
            return;
        }
        self.with_ids(|ids| ids.retain(|&id| id >= floor));
    }
}

/// Entity ID recycling pools and snapshot reuse floors.
#[derive(Debug, Default)]
pub(crate) struct IdRecycling {
    nodes: Arc<NodeFreeIds>,
    rels: Arc<RelFreeIds>,
    /// Lowest node/rel ID eligible for commit-time reuse: IDs below this floor
    /// existed at the last published snapshot (e.g. folder-codec sidecar
    /// `node_ids`/`rel_ids`) and must not be aliased before a checkpoint drops
    /// them. Zero on `:memory:` stores that never restore or publish a snapshot.
    checkpoint_node_floor: AtomicI64,
    checkpoint_rel_floor: AtomicI64,
}

/// High-water IDs captured at a snapshot restore or published checkpoint.
#[derive(Clone, Copy, Debug)]
pub(crate) struct IdFloors {
    pub(crate) node: NodeId,
    pub(crate) rel: RelId,
}

impl IdRecycling {
    pub(crate) fn note_checkpoint_floor(&self, floors: IdFloors) {
        self.checkpoint_node_floor
            .fetch_max(floors.node, Ordering::Relaxed);
        self.checkpoint_rel_floor
            .fetch_max(floors.rel, Ordering::Relaxed);
        self.nodes
            .retain_from(self.checkpoint_node_floor.load(Ordering::Relaxed));
        self.rels
            .retain_from(self.checkpoint_rel_floor.load(Ordering::Relaxed));
    }

    #[inline]
    pub(crate) fn pop_node(&self, is_live: impl Fn(NodeId) -> bool) -> Option<NodeId> {
        let floor = self.checkpoint_node_floor.load(Ordering::Relaxed);
        self.nodes.pop_unless_live(|id| id < floor || is_live(id))
    }

    #[inline]
    pub(crate) fn pop_rel(&self, is_live: impl Fn(RelId) -> bool) -> Option<RelId> {
        let floor = self.checkpoint_rel_floor.load(Ordering::Relaxed);
        self.rels.pop_unless_live(|id| id < floor || is_live(id))
    }

    #[inline]
    pub(crate) fn push_node_if_eligible(&self, id: NodeId) {
        if id >= self.checkpoint_node_floor.load(Ordering::Relaxed) {
            self.nodes.push(id);
        }
    }

    #[inline]
    pub(crate) fn push_rel_if_eligible(&self, id: RelId) {
        if id >= self.checkpoint_rel_floor.load(Ordering::Relaxed) {
            self.rels.push(id);
        }
    }

    pub(crate) fn nodes_arc(&self) -> Arc<NodeFreeIds> {
        Arc::clone(&self.nodes)
    }

    pub(crate) fn rels_arc(&self) -> Arc<RelFreeIds> {
        Arc::clone(&self.rels)
    }
}
