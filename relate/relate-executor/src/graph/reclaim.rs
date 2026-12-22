//! Commit-tail MVCC version reclamation, checkpoint GC, and entity ID recycling.

use std::sync::atomic::{AtomicBool, Ordering};

use relate_names::RelTypeId;

use super::pin::ReclaimHorizon;
use super::*;

/// Tracks whether any commit deferred MVCC version reclamation because a
/// snapshot pin was held; cleared by [`Graph::gc_versions`].
#[derive(Debug, Default)]
pub(super) struct DeferredGc {
    has_pinned_garbage: AtomicBool,
}

impl DeferredGc {
    fn mark(&self) {
        self.has_pinned_garbage.store(true, Ordering::Release);
    }

    fn clear(&self) {
        self.has_pinned_garbage.store(false, Ordering::Release);
    }

    fn is_marked(&self) -> bool {
        self.has_pinned_garbage.load(Ordering::Acquire)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RelReclaimMode {
    /// Called at commit tail after `reclaim_unpinned_rel_deletes` already
    /// pruned delta hops; applies exact incremental `used_bytes` delta.
    CommitTime,
    /// Called during whole-graph `gc_versions`; prunes any remaining orphaned
    /// hops and relies on `gc_versions`'s trailing `recompute_used()`.
    CheckpointGc,
}

/// Three-state floor produced by sampling snapshot pins for reclamation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReclaimFloor {
    /// A reader is mid-claim on a pin slot; no version can be safely reclaimed.
    Claiming,
    /// Settled horizon is 0 (no committed versions dead yet).
    Zero,
    /// Settled non-zero horizon: versions with `xmax != 0 && xmax <= ts` are dead.
    At(u64),
}

impl ReclaimFloor {
    fn defers_commit(self, commit_ts: u64) -> bool {
        match self {
            Self::Claiming => true,
            Self::Zero => commit_ts > 0,
            Self::At(ts) => ts < commit_ts,
        }
    }
}

/// Entities touched by one commit, passed to [`Graph::reclaim_commit_tail`]
/// as a typed bundle so node and relationship slices cannot be transposed.
pub(super) struct TouchedEntities<'a> {
    pub(super) commit_ts: u64,
    pub(super) nodes: &'a [NodeId],
    pub(super) rels: &'a [RelId],
}

/// Oriented dead/remaining label-set pairs collected from a node chain.
pub(super) struct LabelSetPrune {
    pub(super) dead: Vec<relate_names::LabelSetId>,
    pub(super) remaining: Vec<relate_names::LabelSetId>,
}

/// Typed index-pruning payload collected from a node chain before `vers.collect`.
pub(super) enum NodePrune {
    Props {
        labels: LabelSetPrune,
        dead: Vec<Node>,
        remaining: Vec<Node>,
    },
    Labels(LabelSetPrune),
}

/// Typed index-pruning payload for a relationship chain when lazy rel prop pairs exist.
enum RelPrune {
    None,
    Pairs {
        dead: Vec<LiveRel>,
        remaining: Vec<LiveRel>,
    },
}

impl Graph {
    /// Pure pin-horizon probe bounded by `commit_ts`.
    fn reclaim_floor(&self, commit_ts: u64) -> ReclaimFloor {
        match self.reclaim_horizon_at(commit_ts) {
            ReclaimHorizon::Claiming => ReclaimFloor::Claiming,
            ReclaimHorizon::Settled(0) => ReclaimFloor::Zero,
            ReclaimHorizon::Settled(ts) => ReclaimFloor::At(ts),
        }
    }

    pub fn gc_versions(&self) {
        // Clear before sampling `reclaim_floor` so a concurrent commit that
        // marks pinned garbage after this point cannot have its mark overwritten.
        self.deferred_gc.clear();
        let commit_ts = self.commit_ts();
        let floor = self.reclaim_floor(commit_ts);
        if floor.defers_commit(commit_ts) {
            self.deferred_gc.mark();
        }
        let horizon = match floor {
            ReclaimFloor::Claiming => return,
            ReclaimFloor::Zero => 0,
            ReclaimFloor::At(ts) => ts,
        };
        // ADR-0551: the checkpoint's GC pass is the one moment the store may
        // pay the O(chunk) re-encode; a chunk below the watermark stays delta.
        self.compact_adjacency_at_watermark(horizon);
        let nids: Vec<NodeId> = self.nodes.keys();
        for id in nids {
            self.gc_node_chain(id, horizon);
        }
        let rids: Vec<RelId> = self.rels.keys();
        for id in rids {
            self.gc_rel_chain(id, horizon);
        }
        self.recompute_used();
    }

    /// True if any commit deferred version reclamation because a snapshot pin
    /// was active, meaning a checkpoint GC pass has work to do.
    pub fn has_pinned_garbage(&self) -> bool {
        self.deferred_gc.is_marked()
    }

    /// Record the current `next_node_id`/`next_rel_id` as the reuse floor
    /// after a snapshot restore or published checkpoint so IDs present in the
    /// snapshot's sidecar key map are not aliased before a subsequent
    /// checkpoint publishes their deletion.
    pub fn note_checkpoint_id_floor(&self) {
        self.recycling
            .note_checkpoint_floor(super::free_ids::IdFloors {
                node: self.next_node_id(),
                rel: self.next_rel_id(),
            });
    }

    /// Pop a reclaimed node ID safe for reuse.
    pub(crate) fn pop_free_node_id(&self) -> Option<NodeId> {
        self.recycling.pop_node(|id| self.nodes.contains_key(&id))
    }

    /// Pop a reclaimed relationship ID safe for reuse.
    pub(crate) fn pop_free_rel_id(&self) -> Option<RelId> {
        self.recycling.pop_rel(|id| self.rels.contains_key(&id))
    }

    pub(crate) fn free_nodes_arc(&self) -> Arc<NodeFreeIds> {
        self.recycling.nodes_arc()
    }

    pub(crate) fn free_rels_arc(&self) -> Arc<RelFreeIds> {
        self.recycling.rels_arc()
    }

    fn recycle_node_if_eligible(&self, id: NodeId) {
        if self.out_side().sealed().region(id).is_none()
            && self.in_side().sealed().region(id).is_none()
        {
            self.recycling.push_node_if_eligible(id);
        }
    }

    /// ADR-0551 §92: only recycle a relationship ID when neither endpoint has a
    /// sealed chunk for its type (so a recycled ID can never alias a sealed
    /// tombstone) and it was minted at or after the last published snapshot.
    fn recycle_rel_if_eligible(&self, id: RelId, start: NodeId, end: NodeId, type_id: RelTypeId) {
        if self
            .out_side()
            .sealed()
            .region(start)
            .is_none_or(|r| !r.has_chunk(type_id))
            && self
                .in_side()
                .sealed()
                .region(end)
                .is_none_or(|r| !r.has_chunk(type_id))
        {
            self.recycling.push_rel_if_eligible(id);
        }
    }

    /// Run the ordered commit-tail reclamation sequence after publication:
    /// 1. Prune delta hops and streamless tombstones for deleted relationships (ADR-0850).
    /// 2. Drain suspected dead label-index postings (ADR-0595).
    /// 3. Reclaim unpinned dead MVCC versions for touched entities (ADR-1013).
    ///
    /// Samples the pin horizon once so the delete-hop pass and the version
    /// pass observe the exact same horizon — a relationship chain emptied by
    /// pass 3 is guaranteed to have had its delta hops pruned by pass 1.
    pub(super) fn reclaim_commit_tail(&self, deleted: &[RelId], touched: TouchedEntities<'_>) {
        let has_work = !deleted.is_empty() || !touched.nodes.is_empty() || !touched.rels.is_empty();
        let floor = self.reclaim_floor(touched.commit_ts);
        if has_work && floor.defers_commit(touched.commit_ts) {
            self.deferred_gc.mark();
        }
        if let ReclaimFloor::At(horizon) = floor {
            self.reclaim_unpinned_rel_deletes(deleted, horizon);
            self.drain_label_suspects();
            self.reclaim_unpinned_versions(touched, horizon);
        } else {
            self.drain_label_suspects();
        }
    }

    /// Prune the adjacency hops of `deleted` whose tombstone no pinned
    /// snapshot can still see (ADR-0850), bounded by the commit's own
    /// delete count. Without it a delete/recreate loop at one node leaves
    /// every dead hop in the node's delta chunk until the next checkpoint
    /// (forever, on an in-memory store), and every later scan of that
    /// chunk pays for the whole history. A delete a pinned reader can still
    /// see is left untouched: the horizon is the pins' own minimum.
    fn reclaim_unpinned_rel_deletes(&self, deleted: &[RelId], horizon: u64) {
        if deleted.is_empty() {
            return;
        }
        for &id in deleted {
            // The tombstone's stamp and the hop's identity, read off the
            // chain's newest version: a rel the same commit re-created
            // (a reused id) is live again and skipped, as is one a pin
            // still sees.
            let Some((start, end, type_id)) = self.rels.get(&id).and_then(|vers| {
                let v = vers.last();
                // The chain's own dead rule answers the skip.
                v.dead_at(horizon)
                    .then_some((v.live.start, v.live.end, v.live.type_id))
            }) else {
                continue;
            };
            // The sealed region stays — its tombstone is the fold's to
            // resolve — so the refund is the delta tier's floor delta
            // alone, and the admission estimate's sealed terms stand as
            // priced.
            let delta = self.adj_floor_delta(start, end, |out_side, in_side| {
                out_side.remove_keep_region(start, type_id, id);
                in_side.remove_keep_region(end, type_id, id);
            });
            // Reclaim dead tombstones on streamless (never-sealed) zero-hop
            // regions immediately so unpinned deletes leave neither dead
            // tombstones nor empty zero-hop regions behind, and their node/rel
            // IDs become eligible for reuse.
            let sealed_delta = self
                .out_side()
                .sealed()
                .reclaim_streamless_delta(start, horizon)
                + self
                    .in_side()
                    .sealed()
                    .reclaim_streamless_delta(end, horizon);
            self.charge(delta + sealed_delta);
        }
    }

    /// Commit-time reclamation of unpinned dead MVCC versions for the entities
    /// mutated or deleted by this commit, bounded by the commit's own touched
    /// IDs.
    fn reclaim_unpinned_versions(&self, touched: TouchedEntities<'_>, horizon: u64) {
        if !touched.nodes.is_empty() {
            let charge = self.index_charge();
            for &id in touched.nodes {
                self.reclaim_node_chain(id, horizon, Some(&charge));
            }
        }
        for &id in touched.rels {
            self.reclaim_rel_chain(id, horizon, RelReclaimMode::CommitTime);
        }
    }

    pub(super) fn gc_node_chain(&self, id: NodeId, horizon: u64) {
        self.reclaim_node_chain(id, horizon, None);
    }

    fn reclaim_node_chain(
        &self,
        id: NodeId,
        horizon: u64,
        incremental_charge: Option<&crate::memory::IndexCharge>,
    ) {
        let prune_props = !self.indexes.prop_pairs.is_empty();
        let Some(mut vers) = self.nodes.get_mut(&id) else {
            return;
        };
        if !vers.any_dead(horizon) {
            return;
        }
        let before = incremental_charge.map(|charge| self.node_slot_bytes(charge, &vers));
        let mut dead_sets = Vec::new();
        let mut remaining_sets = Vec::new();
        let mut dead_nodes = Vec::new();
        let mut remaining_nodes = Vec::new();
        for v in vers.iter() {
            if v.dead_at(horizon) {
                dead_sets.push(v.live.labels);
                if prune_props {
                    dead_nodes.push(v.live.to_node(id, &self.interner));
                }
            } else {
                remaining_sets.push(v.live.labels);
                if prune_props {
                    remaining_nodes.push(v.live.to_node(id, &self.interner));
                }
            }
        }
        let labels = LabelSetPrune {
            dead: dead_sets,
            remaining: remaining_sets,
        };
        let prune = if prune_props {
            NodePrune::Props {
                labels,
                dead: dead_nodes,
                remaining: remaining_nodes,
            }
        } else {
            NodePrune::Labels(labels)
        };
        let empty = !vers.collect(horizon);
        let after = if empty {
            incremental_charge.map(|_| 0u64)
        } else {
            incremental_charge.map(|charge| self.node_slot_bytes(charge, &vers))
        };
        drop(vers);
        if empty {
            let array_before = incremental_charge.map(|_| self.nodes.array_bytes());
            self.nodes.remove(&id);
            if let Some(before) = array_before {
                self.charge_slot_delta(before, self.nodes.array_bytes());
            }
            self.recycle_node_if_eligible(id);
        }
        if let (Some(before), Some(after)) = (before, after) {
            self.charge_slot_delta(before, after);
        }
        self.prune_node_indexes(id, prune);
    }

    pub(super) fn gc_rel_chain(&self, id: RelId, horizon: u64) {
        self.reclaim_rel_chain(id, horizon, RelReclaimMode::CheckpointGc);
    }

    fn reclaim_rel_chain(&self, id: RelId, horizon: u64, mode: RelReclaimMode) {
        let incremental = mode == RelReclaimMode::CommitTime;
        // Pairs are lazy (ADR-0185): when none was ever built there is
        // nothing to prune, so the dead/remaining collection — two
        // `LiveRel` clones per collected version — is skipped. Checked
        // before the `rels` guard is taken: the pair guard is never taken
        // while a `rels` guard is held. A pair built racing this check
        // keeps the collected ids as stale postings: a superset leak,
        // never a correctness one.
        let prune_pairs = !self.indexes.rel_prop_pairs.is_empty();
        let Some(mut vers) = self.rels.get_mut(&id) else {
            return;
        };
        if !vers.any_dead(horizon) {
            return;
        }
        let before = incremental.then(|| Self::rel_slot_bytes(&vers));
        // LABS-1116: the chain's endpoints and type, needed to prune its
        // adjacency hops when the chain empties. The `any(dead_at)` guard
        // above proves the chain non-empty, and every version of one rel
        // id shares its endpoints (`cow` clones the previous version's
        // endpoints; no operation moves a rel) — and `Chain::last` fails
        // loud on an empty chain, a broken invariant that must not
        // silently skip the prune (F-1-11).
        let newest = vers.last();
        let (start, end, type_id) = (newest.live.start, newest.live.end, newest.live.type_id);
        let prune = if prune_pairs {
            let mut dead = Vec::new();
            let mut remaining = Vec::new();
            for v in vers.iter() {
                if v.dead_at(horizon) {
                    dead.push(v.live.clone());
                } else {
                    remaining.push(v.live.clone());
                }
            }
            RelPrune::Pairs { dead, remaining }
        } else {
            RelPrune::None
        };
        let empty = !vers.collect(horizon);
        let after = if empty {
            incremental.then_some(0u64)
        } else {
            incremental.then(|| Self::rel_slot_bytes(&vers))
        };
        drop(vers);
        if empty {
            let array_before = incremental.then(|| self.rels.array_bytes());
            self.rels.remove(&id);
            if let Some(before) = array_before {
                self.charge_slot_delta(before, self.rels.array_bytes());
            }
            if !incremental {
                // LABS-1116: prune the orphaned hops — without this, a chain
                // the GC collected leaves its hops in adjacency forever, and
                // every later scan pays a `rels` map miss per ghost hop (the
                // per-hop visibility probe stays the authority; this only
                // stops offering it a rel it cannot resolve).
                self.out_side().remove(start, type_id, id);
                self.in_side().remove(end, type_id, id);
            }
            self.recycle_rel_if_eligible(id, start, end, type_id);
        }
        if let (Some(before), Some(after)) = (before, after) {
            self.charge_slot_delta(before, after);
        }
        // Prune after the `rels` guard is released — the pair guard is never
        // taken while a `rels` guard is held.
        if let RelPrune::Pairs { dead, remaining } = prune {
            self.rel_index_drop_unused(id, &dead, &remaining);
        }
    }
}
