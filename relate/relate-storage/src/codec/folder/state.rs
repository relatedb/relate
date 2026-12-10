//! A folder store's open (ADR-0834 §1, ADR-0837): the codec the open
//! supplies and the state every clone of the store's target shares —
//! the folder I/O lock and what the last load resolved: the ontology
//! locator and the files the codec selected (ADR-0863). One owner,
//! carried in the codec's open configuration, so no target constructor
//! defaults a folder-only field. The codec keys a load installed are no
//! shared state: they return with the load ([`FolderKeys`]).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::Duration;

use relate_core::{CancelToken, Result};

use super::{folder_error, FolderCodec};

/// How long a commit waiting for the folder's I/O sleeps between
/// cancellation polls.
const IO_POLL: Duration = Duration::from_millis(20);

/// The folder codec's open configuration: the codec, and the state the
/// store's load, commit gate and checkpoint share. Cloning shares the
/// state.
#[derive(Clone)]
pub struct FolderOpen {
    codec: Arc<dyn FolderCodec>,
    state: Arc<FolderState>,
}

#[derive(Default)]
struct FolderState {
    /// Serializes the folder's file I/O: the checkpoint's journaled
    /// apply and the commit gate's census never interleave.
    io: Mutex<()>,
    /// What the last load resolved — `None` until a load ran.
    loaded: Mutex<Option<LoadedFolder>>,
}

/// One load's resolution, written whole under one lock: the locator
/// and the selection (as the last checkpoint left it).
#[derive(Clone)]
pub(super) struct LoadedFolder {
    pub(super) locator: Option<String>,
    pub(super) selection: Arc<BTreeSet<String>>,
}

impl fmt::Debug for FolderOpen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FolderOpen")
            .field("codec", &self.codec)
            .finish_non_exhaustive()
    }
}

impl FolderOpen {
    /// A folder store's open over `codec`, with no load run yet.
    pub fn new(codec: Arc<dyn FolderCodec>) -> Self {
        Self {
            codec,
            state: Arc::default(),
        }
    }

    pub(crate) fn codec(&self) -> &dyn FolderCodec {
        self.codec.as_ref()
    }

    /// Hold the folder's file I/O for one census or one journaled apply.
    /// A poisoned lock refuses: a panic mid-apply left the folder for the
    /// journal's recovery, never for a census racing it. With `cancel` —
    /// a commit's token, its statement deadline armed — the wait polls it
    /// between short slices and checks it once more when the lock is
    /// held, so a commit queued behind a checkpoint's apply stops on its
    /// cancellation instead of committing late. Without one — the
    /// checkpoint, which carries no token — the wait blocks.
    pub(super) fn hold_io(&self, cancel: Option<&CancelToken>) -> Result<MutexGuard<'_, ()>> {
        let Some(cancel) = cancel else {
            return Ok(self.state.io.lock()?);
        };
        loop {
            match self.state.io.try_lock() {
                Ok(held) => {
                    cancel.check()?;
                    return Ok(held);
                }
                Err(TryLockError::Poisoned(poisoned)) => return Err(poisoned.into()),
                Err(TryLockError::WouldBlock) => {
                    cancel.check()?;
                    std::thread::sleep(IO_POLL);
                }
            }
        }
    }

    /// The load record. A poisoned lock's record is still the record:
    /// every writer replaces or edits it whole, never half.
    fn loaded(&self) -> MutexGuard<'_, Option<LoadedFolder>> {
        self.state
            .loaded
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The locator and selection the store's last load resolved: the
    /// guarded set of every census and guard after it. A target no load
    /// ran for refuses.
    pub(super) fn resolved(&self) -> Result<LoadedFolder> {
        self.loaded().clone().ok_or_else(|| {
            folder_error(
                self.codec.name(),
                "no load has selected the folder's files yet",
            )
        })
    }

    /// The selection once a checkpoint landed: the codec's files the
    /// folder now holds. The checkpoint's census resolved the load
    /// record ([`Self::resolved`]) before it applied anything.
    pub(super) fn reselect(&self, selection: BTreeSet<String>) {
        self.loaded()
            .as_mut()
            .expect("the checkpoint's census resolved the load record")
            .selection = Arc::new(selection);
    }

    /// Record what one load resolved: the locator its config read
    /// declared and the files the codec selected.
    pub(super) fn record_load(&self, locator: Option<&str>, selection: Arc<BTreeSet<String>>) {
        *self.loaded() = Some(LoadedFolder {
            locator: locator.map(str::to_owned),
            selection,
        });
    }
}

/// What a folder load keyed (ADR-0834 §4): the codec key of every node
/// it installed, by engine id, so a refusal names an element the way the
/// files do (ADR-0837). It returns with the load, beside the snapshot
/// ([`crate::ReadonlyStore::folder_keys`]).
#[derive(Debug)]
pub struct FolderKeys {
    codec: String,
    nodes: BTreeMap<i64, String>,
}

impl FolderKeys {
    pub(super) fn new(codec: &str, nodes: BTreeMap<i64, String>) -> Self {
        Self {
            codec: codec.to_string(),
            nodes,
        }
    }

    /// The codec the keys are spelled in.
    pub fn codec(&self) -> &str {
        &self.codec
    }

    /// The codec key the load installed node `id` under; `None` for a
    /// node no file holds (a WAL replay created it).
    pub fn key_of(&self, id: i64) -> Option<&str> {
        self.nodes.get(&id).map(String::as_str)
    }
}
