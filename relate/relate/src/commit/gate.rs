//! The store's commit gate (ADR-0837 §1): always present on
//! [`Shared`], inert on every store but a folder store. On a folder
//! store every local commit enters it before it reads the state it
//! writes over — taking the store's turn, which serializes the store's
//! commits from there through the WAL append, so the state the gate
//! encodes is exactly the state that lands — and is admitted through
//! its ticket before the append: a dry-run encode of the state it would
//! leave, a refusal failing the commit with nothing written. The WAL
//! append takes only admitted redo, so no writer reaches the WAL without
//! passing the gate. The folder's file I/O (the census against a
//! checkpoint's apply) is the storage folder state's own lock
//! ([`relate_storage::FolderOpen`]); the turn only orders commits. (The
//! open's and every reload's check of the loaded files is the load
//! phase's own, [`crate::check_loaded_folder`].)

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use relate_executor::{ExecGraph, RedoOp};
use relate_storage::StoreTarget;

use super::bulk_batch::GroupBatchCommit;
use crate::{CancelToken, Error, Result, Shared};

/// How long a waiting committer sleeps between cancellation polls.
const TURN_POLL: Duration = Duration::from_millis(20);

/// The store's commit gate: a folder store's turn, or inert on every
/// other store.
pub(crate) enum CommitGate {
    Folder(Arc<FolderStore>),
    Inert,
}

/// One folder store's gate state: the commit turn, held by at most one
/// committer.
#[derive(Default)]
pub(crate) struct FolderStore {
    held: Mutex<bool>,
    freed: Condvar,
}

/// A held turn, released on drop. Owned, so a commit's turn can cross to
/// the worker that flushes it.
pub(crate) struct FolderTurn(Arc<FolderStore>);

impl CommitGate {
    /// The gate of `store`: a folder store's, or the inert one.
    pub(crate) fn of(store: &StoreTarget) -> Self {
        match store.folder() {
            Some(_) => Self::Folder(Arc::default()),
            None => Self::Inert,
        }
    }

    /// Enter the gate for one commit, before the commit reads the state
    /// it writes over: on a folder store, wait for the store's turn under
    /// `cancel` — the statement's cancellation and its deadline.
    pub(crate) fn enter(&self, cancel: &CancelToken) -> Result<CommitTicket> {
        Ok(match self {
            Self::Folder(folder) => CommitTicket::Folder {
                turn: folder.turn(cancel)?,
                cancel: cancel.clone(),
            },
            Self::Inert => CommitTicket::Inert,
        })
    }

    /// Whether the store admits a pipelined write batch (ADR-0642): a
    /// folder store never does (ADR-0837 §1) — a batch's statements
    /// answer SUCCESS before their one commit, so each commits, refused
    /// or not, before its own answer.
    pub(crate) fn admits_write_batch(&self) -> bool {
        matches!(self, Self::Inert)
    }
}

impl FolderStore {
    /// The turn flag. Poison or not, the flag is the turn's whole state
    /// and every writer sets it whole, so a panic elsewhere never wedges
    /// the store: acquire and release recover the guard alike.
    fn held(&self) -> MutexGuard<'_, bool> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait for the store's turn, polling `cancel` between slices.
    fn turn(self: &Arc<Self>, cancel: &CancelToken) -> Result<FolderTurn> {
        let mut held = self.held();
        while *held {
            cancel.check()?;
            held = self
                .freed
                .wait_timeout(held, TURN_POLL)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        *held = true;
        Ok(FolderTurn(Arc::clone(self)))
    }
}

impl Drop for FolderTurn {
    fn drop(&mut self) {
        *self.0.held() = false;
        self.0.freed.notify_one();
    }
}

/// One commit's pass through the gate, held from before the commit reads
/// the state it writes over through its WAL append: a folder store's
/// turn, or the inert gate's.
pub(crate) enum CommitTicket {
    /// The held turn, released when the ticket drops, and the commit's
    /// token the admission's wait for the folder's I/O polls.
    Folder {
        turn: FolderTurn,
        cancel: CancelToken,
    },
    Inert,
}

/// Redo the gate admitted — the one form
/// [`try_wal_commit`](super::try_wal_commit) takes.
pub(crate) struct AdmittedRedo(Vec<RedoOp>);

impl CommitTicket {
    /// Admit `ops`, written over the state at `snapshot_ts`, with `view`
    /// showing the store's state once they land. On a folder store a
    /// commit that writes anything is validated against the codec — and
    /// a commit whose snapshot another commit landed past (one that read
    /// its state before it entered the gate) is a retryable conflict,
    /// since the state `view` shows is then not the state that lands.
    pub(crate) fn admit(
        &self,
        shared: &Shared,
        view: &ExecGraph<'_>,
        snapshot_ts: u64,
        ops: Vec<RedoOp>,
    ) -> Result<AdmittedRedo> {
        if let (Self::Folder { turn, cancel }, false) = (self, ops.is_empty()) {
            if shared.graph.commit_ts() != snapshot_ts {
                return Err(Error::conflict());
            }
            validate_folder_state(turn, cancel, &shared.store, view)?;
        }
        Ok(AdmittedRedo(ops))
    }
}

/// Validate the graph `view` shows — the store's whole state once the
/// commit lands — against the folder codec, writing nothing, under the
/// store's turn (`_held`, the proof the caller holds it); the wait for
/// the folder's I/O stops on `cancel`.
fn validate_folder_state(
    _held: &FolderTurn,
    cancel: &CancelToken,
    store: &StoreTarget,
    view: &ExecGraph<'_>,
) -> Result<()> {
    let nodes = view
        .all_node_ids()
        .into_iter()
        .map(|id| {
            view.node(id)
                .ok_or_else(|| Error::internal(format!("node {id} is listed but unreadable")))
        })
        .collect::<Result<Vec<_>>>()?;
    let rels = view
        .all_rel_ids()
        .into_iter()
        .map(|id| {
            view.rel(id).ok_or_else(|| {
                Error::internal(format!("relationship {id} is listed but unreadable"))
            })
        })
        .collect::<Result<Vec<_>>>()?;
    relate_storage::validate_folder_commit(store, &nodes, &rels, cancel)
}

impl AdmittedRedo {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn into_ops(self) -> Vec<RedoOp> {
        self.0
    }

    /// Redo a test hands the WAL append without a gate.
    #[cfg(test)]
    pub(crate) fn unchecked(ops: Vec<RedoOp>) -> Self {
        Self(ops)
    }
}

/// The ADR-0210 batch-commit sink as the executor sees it: each batch
/// admitted through the statement's ticket over the statement's view —
/// its writes over the previous batch's commit — then committed.
pub(super) struct AdmittingBatch<'a> {
    pub(super) sink: &'a GroupBatchCommit,
    pub(super) ticket: &'a CommitTicket,
    pub(super) view: &'a ExecGraph<'a>,
}

impl relate_executor::BatchCommit for AdmittingBatch<'_> {
    fn commit_batch(&self, ops: Vec<RedoOp>, snapshot_ts: u64) -> Result<u64> {
        let redo = self
            .ticket
            .admit(&self.sink.shared, self.view, snapshot_ts, ops)?;
        self.sink.commit(redo, snapshot_ts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> Arc<FolderStore> {
        Arc::default()
    }

    #[test]
    fn a_waiting_turn_stops_on_its_cancellation() {
        let store = store();
        let held = store.turn(&CancelToken::new()).unwrap();
        let token = CancelToken::new();
        let waiter = {
            let store = Arc::clone(&store);
            let token = token.clone();
            std::thread::spawn(move || store.turn(&token).map(drop))
        };
        token.cancel();
        assert!(matches!(waiter.join().unwrap(), Err(Error::Cancelled)));
        drop(held);
        drop(store.turn(&CancelToken::new()).unwrap());
    }

    #[test]
    fn a_poisoned_turn_lock_still_releases_and_grants_turns() {
        let store = store();
        let held = store.turn(&CancelToken::new()).unwrap();
        let poisoner = Arc::clone(&store);
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.held.lock().unwrap();
            panic!("poison the turn's lock");
        })
        .join();
        assert!(store.held.is_poisoned());
        drop(held);
        assert!(!*store.held(), "the poisoned turn was still released");
        let next = store
            .turn(&CancelToken::new())
            .expect("a poisoned lock still grants the next turn");
        assert!(*store.held());
        drop(next);
        assert!(!*store.held());
    }
}
