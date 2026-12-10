//! The write window (ADR-0015 / ADR-0665): `begin_write` opens it,
//! `commit_write` publishes after the WAL fsync, `abort_write` rolls the
//! window's versions back, and the commit-time reclaim of unpinned
//! relationship deletes (ADR-0850) rides the publish. Split out of
//! `graph/mod.rs` — the one lifecycle, its redo buffer, and its reclaim
//! in one place.

use super::*;

impl Graph {
    /// Begin a write statement: versions get xmin = commit_ts+1 until publish.
    /// Returns `Execution` if the next timestamp is the unsupported sentinel.
    pub fn begin_write(&self) -> Result<()> {
        // `checked_add` catches the overflow; `begin_write_at` owns the
        // sentinel rejection.
        let ts = self
            .commit_ts()
            .checked_add(1)
            .ok_or_else(|| relate_core::Error::execution("write timestamp exhausted"))?;
        self.begin_write_at(ts)
    }

    /// Begin a write with an explicit txn id (ADR-0015 optimistic snapshot).
    /// Returns `Execution` if `write_ts` is the unsupported sentinel.
    pub fn begin_write_at(&self, write_ts: u64) -> Result<()> {
        if write_ts == u64::MAX {
            return Err(relate_core::Error::execution("write timestamp exhausted"));
        }
        self.write_epoch.fetch_add(1, Ordering::Release);
        self.in_write.store(true, Ordering::Release);
        self.write_ts.store(write_ts, Ordering::Release);
        self.pending_redo.lock().unwrap().clear();
        self.record_redo.store(true, Ordering::Release);
        self.reset_stats();
        Ok(())
    }

    pub fn pending_commit_ts(&self) -> u64 {
        self.write_ts.load(Ordering::Acquire)
    }

    pub fn take_redo(&self) -> Vec<RedoOp> {
        std::mem::take(&mut *self.pending_redo.lock().unwrap())
    }

    /// The write window's one close: publish `commit_ts`, feed the
    /// attached store the rows this commit changed, then the shared
    /// window end — a graph that took a write is live, whatever shape its
    /// version chains hold.
    pub(super) fn end_write(&self, commit_ts: u64) {
        // ADR-0665's feed ordering: the store's delta holds the
        // publication's rows BEFORE a reader can resolve ts = commit_ts.
        // Storing published_ts first opened a window where a reader
        // resolved the new ts and the store — whose delta was still
        // empty — answered point reads from its pre-commit columns
        // beside the compact records' committed rows: a torn row. The
        // feed's materialization reads the write window's own rows at
        // the passed ts, never published_ts, so this order is the one
        // both halves agree on; a reader at an older ts ignores the
        // newer delta version, exactly as before.
        self.publish_to_prop_store(commit_ts);
        self.set_commit_ts(commit_ts);
        self.close_window();
        self.close_restoring();
    }

    /// Drop the in-flight flag and the buffered redo — the half of the
    /// window's end a commit and an abort share. An abort leaves the restore
    /// phase alone: it never opened a load, and the phase is the load's
    /// guard, not the write's.
    fn close_window(&self) {
        self.in_write.store(false, Ordering::Release);
        self.pending_redo.lock().unwrap().clear();
    }

    /// Publish after WAL fsync.
    pub fn commit_write(&self) {
        // ADR-0850: this commit's relationship deletes, read off the redo
        // buffer before the window's close clears it — reclaimed below
        // once no pinned snapshot can see them. The apply path collects
        // its own (its redo recorder is off) and reclaims at its tail.
        let deleted: Vec<RelId> = self
            .pending_redo
            .lock()
            .unwrap()
            .iter()
            .filter_map(|op| match op {
                RedoOp::DeleteRel { id } => Some(*id),
                _ => None,
            })
            .collect();
        self.end_write(self.write_ts.load(Ordering::Acquire));
        self.reclaim_unpinned_rel_deletes(&deleted);
    }

    /// Prune the adjacency hops of `deleted` whose tombstone no pinned
    /// snapshot can still see (ADR-0850), bounded by the commit's own
    /// delete count. Without it a delete/recreate loop at one node leaves
    /// every dead hop in the node's delta chunk until the next checkpoint
    /// (forever, on an in-memory store), and every later scan of that
    /// chunk pays for the whole history. The version chain itself stays
    /// for the checkpoint GC — only the hop, the structure every scan
    /// walks, is pruned — and a delete a pinned reader can still see is
    /// left untouched: the horizon is the pins' own minimum. The charge
    /// is the adjacency floor's before/after, the delete path's own
    /// accounting spelling.
    pub(super) fn reclaim_unpinned_rel_deletes(&self, deleted: &[RelId]) {
        if deleted.is_empty() {
            return;
        }
        let horizon = self.gc_horizon();
        if horizon == 0 {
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
            self.charge(delta);
        }
    }

    pub fn abort_write(&self) {
        let ts = self.write_ts.load(Ordering::Acquire);
        self.nodes.retain(|_, vers| vers.abort(ts));
        self.rels.retain(|_, vers| vers.abort(ts));
        // An aborted write never reaches the attached store's feed.
        self.attached_store.clear();
        self.rebuild_adj();
        // ADR-0864: the aborted window's ops moved the property counts too.
        self.rebuild_property_counts();
        self.rebuild_indexes();
        self.write_epoch.fetch_add(1, Ordering::Release);
        self.close_window();
    }
}
