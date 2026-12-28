//! The detached rotation checkpoint a commit over a closed WAL segment
//! starts: when one is due, and the wait for it. The layout (WAL directory,
//! checkpoint image) is read through the typed `SnapshotCodecKind`
//! vocabulary; the one thing read off the disk is whether a closed segment
//! holds frames, because the engine exposes no "checkpoint in flight" fact.
//! A wrong inference fails loudly: `settle` panics on timeout and
//! `checkpoint_due` on any unexpected error.

use std::time::{Duration, Instant};

use relate::SnapshotCodecKind;
use relate_storage::Vfs;
use relate_test_support::crash_vfs::{CrashVfs, VfsEvent};

use super::Sut;

/// The snapshot codec a new store of this build gets, whose layout (WAL
/// directory, checkpoint image) the model reads through the typed
/// vocabulary.
pub(super) fn codec() -> SnapshotCodecKind {
    SnapshotCodecKind::default()
}

/// The path prefix of the WAL segment files.
pub(super) fn wal_prefix() -> String {
    format!("{}/", codec().wal_dir())
}

impl Sut {
    /// Whether a commit now ends by scheduling a detached rotation
    /// checkpoint: a closed WAL segment (every one but the newest, the file
    /// names being zero-padded ids) holds frames beyond its magic header.
    pub(super) fn checkpoint_due(&self) -> bool {
        let mut names = self
            .vfs
            .list_dir(codec().wal_dir())
            .expect("the store has a wal directory");
        names.sort();
        names.pop();
        names.iter().any(|name| {
            let path = format!("{}{name}", wal_prefix());
            match self.vfs.metadata(&path) {
                Ok(meta) => meta.len > relate_storage::MAGIC.len() as u64,
                // Recycled by a background checkpoint since the listing:
                // gone, not due. Any other failure is a harness error.
                Err(e) => {
                    assert!(
                        !self.vfs.exists(&path).expect("exists on a live vfs"),
                        "metadata of the present segment {path} failed: {e}"
                    );
                    false
                }
            }
        })
    }

    /// The trace length now: the `lo` of a later [`Sut::wal_segment_removed_since`].
    pub(super) fn trace_len(&self) -> usize {
        self.vfs.trace_len()
    }

    /// Whether a WAL segment was removed since `trace[lo..]` began: a
    /// detached checkpoint recycled one.
    pub(super) fn wal_segment_removed_since(&self, lo: usize) -> bool {
        let prefix = wal_prefix();
        self.vfs.trace()[lo..]
            .iter()
            .any(|e| matches!(e, VfsEvent::Remove { path } if path.starts_with(&prefix)))
    }

    /// Wait for the detached rotation checkpoint a due commit may have
    /// started (`trace[lo..]`). It writes to the disk on its own thread,
    /// concurrently with the next step, and the engine exposes no fact for
    /// "in flight", so the wait reads the trace: the checkpoint has acted
    /// once it renames the codec's checkpoint objects into place or removes
    /// a WAL segment, and is over when the trace then stays quiet for 50 ms.
    /// A "due" segment whose frames the engine discards (an unacknowledged
    /// tail) starts no checkpoint: the trace stays quiet for the 200 ms
    /// grace and the wait ends. A trace still moving, or a checkpoint that
    /// acted and never quiets, past 2 s panics: red, never a pass.
    pub(super) fn settle(&self, lo: usize) {
        const QUIET: Duration = Duration::from_millis(50);
        const GRACE: Duration = Duration::from_millis(200);
        let started = Instant::now();
        let acted = |vfs: &CrashVfs| {
            let prefix = wal_prefix();
            vfs.trace()[lo..].iter().any(|e| match e {
                VfsEvent::Rename { to, .. } => codec().checkpoint_objects().contains(&to.as_str()),
                VfsEvent::Remove { path } => path.starts_with(&prefix),
                _ => false,
            })
        };
        let (mut length, mut quiet_since) = (self.vfs.trace_len(), Instant::now());
        let mut acted_yet = acted(&self.vfs);
        loop {
            let quiet = quiet_since.elapsed();
            if quiet >= GRACE || (acted_yet && quiet >= QUIET) {
                return;
            }
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "the detached rotation checkpoint did not settle within 2 s \
                 (acted: {acted_yet}; a deadlock or a stalled checkpoint)"
            );
            std::thread::sleep(Duration::from_millis(1));
            let now = self.vfs.trace_len();
            if now != length {
                (length, quiet_since) = (now, Instant::now());
                acted_yet = acted_yet || acted(&self.vfs);
            }
        }
    }
}
