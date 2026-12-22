//! Ledger of reclaimed entity IDs borrowed by a [`super::WriteScratch`].
//!
//! IDs are returned to their typed graph free pool on statement/batch rollback
//! or `Drop`, and cleared when the scratch hands its redo log off to commit.

use std::sync::Arc;

use relate_core::{NodeId, RelId};

use crate::graph::{NodeFreeIds, RelFreeIds};

struct BorrowedIds<P> {
    pool: Arc<P>,
    ids: Vec<i64>,
}

impl<P> BorrowedIds<P> {
    fn new(pool: Arc<P>) -> Self {
        Self {
            pool,
            ids: Vec::new(),
        }
    }

    fn len(&self) -> usize {
        self.ids.len()
    }

    fn push(&mut self, id: i64) {
        self.ids.push(id);
    }

    fn clear(&mut self) {
        self.ids.clear();
    }
}

/// Lengths of the borrowed free-list ID buffers captured at a rollback mark.
#[derive(Clone, Copy, Debug)]
pub(super) struct BorrowedLens {
    nodes: usize,
    rels: usize,
}

impl BorrowedLens {
    pub(super) const fn start() -> Self {
        Self { nodes: 0, rels: 0 }
    }
}

/// Per-scratch ledger of borrowed reclaimed node and relationship IDs.
#[derive(Default)]
pub(super) struct BorrowedLedger {
    nodes: Option<BorrowedIds<NodeFreeIds>>,
    rels: Option<BorrowedIds<RelFreeIds>>,
}

impl BorrowedLedger {
    pub(super) fn lens(&self) -> BorrowedLens {
        BorrowedLens {
            nodes: self.nodes.as_ref().map_or(0, BorrowedIds::len),
            rels: self.rels.as_ref().map_or(0, BorrowedIds::len),
        }
    }

    pub(super) fn record_node(&mut self, id: NodeId, pool: Arc<NodeFreeIds>) {
        self.nodes
            .get_or_insert_with(|| BorrowedIds::new(pool))
            .push(id);
    }

    pub(super) fn record_rel(&mut self, id: RelId, pool: Arc<RelFreeIds>) {
        self.rels
            .get_or_insert_with(|| BorrowedIds::new(pool))
            .push(id);
    }

    pub(super) fn return_since(&mut self, lens: BorrowedLens) {
        if let Some(borrowed) = &mut self.nodes {
            if borrowed.ids.len() > lens.nodes {
                borrowed.pool.push_many(borrowed.ids.drain(lens.nodes..));
            }
        }
        if let Some(borrowed) = &mut self.rels {
            if borrowed.ids.len() > lens.rels {
                borrowed.pool.push_many(borrowed.ids.drain(lens.rels..));
            }
        }
    }

    pub(super) fn clear(&mut self) {
        if let Some(borrowed) = &mut self.nodes {
            borrowed.clear();
        }
        if let Some(borrowed) = &mut self.rels {
            borrowed.clear();
        }
    }
}

impl Drop for BorrowedLedger {
    fn drop(&mut self) {
        self.return_since(BorrowedLens::start());
    }
}
