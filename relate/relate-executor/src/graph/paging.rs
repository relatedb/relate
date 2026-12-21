//! Bounded-window hop paging for graph adjacency traversals.
//!
//! Provides [`HopBuf`], [`HopWalk`], and [`HOP_BATCH`] so neighbor scans over
//! high-degree nodes retain at most [`HOP_BATCH`] hops in flight, keeping peak
//! workspace independent of node degree.

use std::ops::{Deref, DerefMut};

use relate_core::{NodeId, RelId};
use relate_ir::Direction;

use crate::store::RelTypes;

use super::adjacency::{AdjSide, HopPagePos};
use super::Graph;

/// Most hops one [`Graph::try_for_each_hop_batch_resolved_at`] call resolves.
pub(crate) const HOP_BATCH: usize = 256;

/// One resolved hop of the batched reader: the relationship and the node it
/// reaches from the node being walked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PeerHop {
    pub(crate) peer: NodeId,
    pub(crate) rid: RelId,
}

/// The reusable buffers of a batched hop read: the node's hop ids copied
/// out of the adjacency guard and the resolved [`PeerHop`] batch. A
/// read keeps them across nodes, so a hop list is never allocated per node;
/// they grow to the largest degree seen. Cloning yields an empty value: a
/// copy of a search must never carry a node's hop list.
#[derive(Default)]
pub(crate) struct HopBuf {
    pub(super) ids: Vec<RelId>,
    pub(super) hops: Vec<PeerHop>,
    pub(super) sealed: Vec<crate::adjacency::Hop>,
    pub(super) sealed_type_idx: Option<usize>,
}

impl HopBuf {
    /// Forget the batch a collecting walk left behind.
    pub(crate) fn clear_hops(&mut self) {
        self.hops.clear();
    }

    /// Append one collected hop for [`Self::emit_batches`].
    pub(crate) fn push_hop(&mut self, hop: PeerHop) {
        self.hops.push(hop);
    }

    /// Call `f` once per slice of at most [`HOP_BATCH`] collected hops: the
    /// one batching rule, shared by the walk that resolves per batch and
    /// the one that collects first.
    pub(crate) fn emit_batches<E>(
        &self,
        f: impl FnMut(&[PeerHop]) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        self.hops.chunks(HOP_BATCH).try_for_each(f)
    }

    /// The exact heap capacity in bytes retained by the hop and id buffers.
    pub(crate) fn retained_bytes(&self) -> u64 {
        crate::memory::vec_heap_exact(self.ids.capacity(), std::mem::size_of::<RelId>() as u64)
            .saturating_add(crate::memory::vec_heap_exact(
                self.hops.capacity(),
                std::mem::size_of::<PeerHop>() as u64,
            ))
            .saturating_add(crate::memory::vec_heap_exact(
                self.sealed.capacity(),
                std::mem::size_of::<crate::adjacency::Hop>() as u64,
            ))
    }
}

impl Clone for HopBuf {
    fn clone(&self) -> Self {
        Self::default()
    }
}

/// Buffer storage slot: either an owned [`HopBuf`] or a borrowed `&mut HopBuf`.
pub(crate) enum HopBufSlot<'b> {
    Owned(HopBuf),
    Borrowed(&'b mut HopBuf),
}

impl Deref for HopBufSlot<'_> {
    type Target = HopBuf;
    fn deref(&self) -> &HopBuf {
        match self {
            HopBufSlot::Owned(b) => b,
            HopBufSlot::Borrowed(b) => b,
        }
    }
}

impl DerefMut for HopBufSlot<'_> {
    fn deref_mut(&mut self) -> &mut HopBuf {
        match self {
            HopBufSlot::Owned(b) => b,
            HopBufSlot::Borrowed(b) => b,
        }
    }
}

/// A resumable walk over a node's visible hops yielding at most [`HOP_BATCH`]
/// neighbors per batch. Reuses internal buffers across refills.
pub(crate) struct HopWalk<'a, 'b> {
    node: NodeId,
    dir: Direction,
    ts: u64,
    types: RelTypes,
    buf: HopBufSlot<'b>,
    sides: [Option<(AdjSide<'a>, Direction)>; 2],
    side_idx: usize,
    pos: HopPagePos,
}

impl<'a> HopWalk<'a, 'static> {
    /// Open a new resumable walk over `node`'s visible hops at `ts`.
    pub(crate) fn new(
        graph: &'a Graph,
        node: NodeId,
        dir: Direction,
        ts: u64,
        types: RelTypes,
    ) -> Self {
        Self::with_slot(
            graph,
            node,
            dir,
            ts,
            types,
            HopBufSlot::Owned(HopBuf::default()),
        )
    }
}

impl<'a, 'b> HopWalk<'a, 'b> {
    /// Open a new resumable walk reusing a caller-owned [`HopBuf`].
    pub(crate) fn with_borrowed_buf(
        graph: &'a Graph,
        node: NodeId,
        dir: Direction,
        ts: u64,
        types: RelTypes,
        buf: &'b mut HopBuf,
    ) -> Self {
        Self::with_slot(graph, node, dir, ts, types, HopBufSlot::Borrowed(buf))
    }

    fn with_slot(
        graph: &'a Graph,
        node: NodeId,
        dir: Direction,
        ts: u64,
        types: RelTypes,
        buf: HopBufSlot<'b>,
    ) -> Self {
        let mut sides = [None, None];
        for (i, (side, scan_dir)) in graph.sides(dir).enumerate() {
            sides[i] = Some((side, scan_dir));
        }
        HopWalk {
            node,
            dir,
            ts,
            types,
            buf,
            sides,
            side_idx: 0,
            pos: HopPagePos::default(),
        }
    }

    /// Pull the next batch of at most [`HOP_BATCH`] resolved visible hops, or `None` if done.
    pub(crate) fn next_batch(&mut self, graph: &Graph) -> Option<&[PeerHop]> {
        self.buf.hops.clear();
        while self.buf.hops.len() < HOP_BATCH {
            let Some(Some((side, scan_dir))) = self.sides.get(self.side_idx).copied() else {
                break;
            };
            let needed = HOP_BATCH - self.buf.hops.len();
            self.buf.ids.clear();
            side.copy_hop_ids_page(
                &mut self.pos,
                self.node,
                self.ts,
                &self.types,
                needed,
                &mut self.buf,
            );
            if self.buf.ids.is_empty() {
                self.side_idx += 1;
                self.pos = HopPagePos::default();
                self.buf.sealed.clear();
                self.buf.sealed_type_idx = None;
                continue;
            }
            let skip_self_loops = self.dir == Direction::Both && scan_dir == Direction::Incoming;
            let HopBuf { ids, hops, .. } = &mut *self.buf;
            graph
                .resolve_visible_endpoints(ids, self.ts, |rid, start, end| {
                    if skip_self_loops && start == end {
                        return Ok::<(), std::convert::Infallible>(());
                    }
                    if let Some(peer) = crate::store::hop_other(self.node, start, end, self.dir) {
                        hops.push(PeerHop { peer, rid });
                    }
                    Ok(())
                })
                .expect("endpoint resolution is infallible");
        }
        if self.buf.hops.is_empty() {
            None
        } else {
            Some(&self.buf.hops)
        }
    }

    /// Exact heap bytes retained by the walk's internal buffers.
    pub(crate) fn retained_bytes(&self) -> u64 {
        self.buf.retained_bytes()
    }
}
