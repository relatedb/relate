//! The append lifecycle tests: records-after reads across rotate and
//! recycle, the sync/barrier contract on file and bundle VFSes, and
//! rotate's fd and barrier behavior. Split from the root test module so
//! neither file creeps past the 1k-line boundary; the shared
//! frame-writing helpers stay there and arrive through the glob.

use super::*;

use relate_test_support::crash_vfs::{
    crash_image, CrashPolicy, EntryDurability, Persistence, VfsEvent,
};

/// The `VfsEvent` stream the test VFS and its file handles append to.
struct Trace(std::sync::Mutex<Vec<VfsEvent>>);

impl Trace {
    fn new() -> Arc<Self> {
        Arc::new(Self(std::sync::Mutex::new(Vec::new())))
    }

    fn record(&self, event: VfsEvent) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).push(event);
    }

    fn events(&self) -> Vec<VfsEvent> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// A durable `MemoryVfs` recording the crash-model trace. The shared
/// `crash_vfs` wrappers implement the test-support crate's own
/// `relate-storage` instance, which a lib unit test cannot pass to this
/// crate's `Wal`; this adapter records the same `VfsEvent` stream so the
/// crash image is built by the one shared `crash_image` model.
pub(super) struct TraceVfs {
    inner: MemoryVfs,
    trace: Arc<Trace>,
}

impl TraceVfs {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: MemoryVfs::new(),
            trace: Trace::new(),
        })
    }

    fn record(&self, event: VfsEvent) {
        self.trace.record(event);
    }

    pub(super) fn trace(&self) -> Vec<VfsEvent> {
        self.trace.events()
    }
}

impl Vfs for TraceVfs {
    fn durable(&self) -> bool {
        true
    }
    fn create_dir_all(&self, path: &str) -> Result<()> {
        self.inner.create_dir_all(path)
    }
    fn create_dir_all_for_atomic(&self, path: &str) -> Result<()> {
        self.inner.create_dir_all_for_atomic(path)
    }
    fn list_dir(&self, path: &str) -> Result<Vec<String>> {
        self.inner.list_dir(path)
    }
    fn exists(&self, path: &str) -> Result<bool> {
        self.inner.exists(path)
    }
    fn metadata(&self, path: &str) -> Result<VfsMeta> {
        self.inner.metadata(path)
    }
    fn open(&self, path: &str, opts: VfsOpen) -> Result<Box<dyn VfsFile>> {
        if opts.reads_only() {
            return self.inner.open(path, opts);
        }
        let existed = self.inner.exists(path)?;
        let file = self.inner.open(path, opts)?;
        if !existed {
            self.record(VfsEvent::Create {
                path: path.to_string(),
            });
        } else if opts.truncate {
            self.record(VfsEvent::SetLen {
                path: path.to_string(),
                len: 0,
            });
        }
        Ok(Box::new(TraceFile {
            inner: file,
            path: path.to_string(),
            append: opts.append,
            trace: Arc::clone(&self.trace),
        }))
    }
    fn remove_file(&self, path: &str) -> Result<()> {
        let existed = self.inner.exists(path)?;
        self.inner.remove_file(path)?;
        if existed {
            self.record(VfsEvent::Remove {
                path: path.to_string(),
            });
        }
        Ok(())
    }
    fn remove_dir_all(&self, path: &str) -> Result<()> {
        self.inner.remove_dir_all(path)?;
        self.record(VfsEvent::RemoveTree {
            path: path.to_string(),
        });
        Ok(())
    }
    fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.inner.rename(from, to)?;
        self.record(VfsEvent::Rename {
            from: from.to_string(),
            to: to.to_string(),
        });
        Ok(())
    }
    fn sync_dir(&self, path: &str) -> Result<()> {
        self.inner.sync_dir(path)?;
        self.record(VfsEvent::DirSync {
            dir: path.to_string(),
        });
        Ok(())
    }
}

struct TraceFile {
    inner: Box<dyn VfsFile>,
    path: String,
    append: bool,
    trace: Arc<Trace>,
}

impl TraceFile {
    fn record(&self, event: VfsEvent) {
        self.trace.record(event);
    }
}

impl VfsFile for TraceFile {
    fn write_all(&mut self, buf: &[u8]) -> Result<()> {
        let off = if self.append {
            self.inner.len()?
        } else {
            self.inner.stream_position()?
        };
        self.inner.write_all(buf)?;
        if !buf.is_empty() {
            self.record(VfsEvent::Write {
                path: self.path.clone(),
                off,
                data: buf.to_vec(),
            });
        }
        Ok(())
    }
    fn read_exact(&mut self, buf: &mut [u8]) -> Result<()> {
        self.inner.read_exact(buf)
    }
    fn seek(&mut self, pos: std::io::SeekFrom) -> Result<u64> {
        self.inner.seek(pos)
    }
    fn sync_all(&mut self) -> Result<()> {
        self.inner.sync_all()?;
        self.record(VfsEvent::FileSync {
            path: self.path.clone(),
        });
        Ok(())
    }
    fn durability_barrier(&mut self) -> Result<()> {
        self.inner.durability_barrier()?;
        self.record(VfsEvent::Barrier {
            path: self.path.clone(),
        });
        Ok(())
    }
    fn set_len(&mut self, len: u64) -> Result<()> {
        self.inner.set_len(len)?;
        self.record(VfsEvent::SetLen {
            path: self.path.clone(),
            len,
        });
        Ok(())
    }
    fn len(&self) -> Result<u64> {
        self.inner.len()
    }
}

/// Open a writable WAL on `vfs` at the shared `wal` prefix.
fn trace_wal(vfs: &Arc<TraceVfs>) -> Wal {
    Wal::open(Arc::clone(vfs) as Arc<dyn Vfs>, "wal", 0).unwrap()
}

fn barrier_paths(vfs: &TraceVfs) -> Vec<String> {
    vfs.trace()
        .into_iter()
        .filter_map(|event| match event {
            VfsEvent::Barrier { path } => Some(path),
            _ => None,
        })
        .collect()
}

/// The WAL records the pessimistic power-loss image of `vfs` recovers, in
/// replay order.
fn recovered_lsns(vfs: &TraceVfs) -> Vec<u64> {
    let trace = vfs.trace();
    let policy = CrashPolicy::pessimistic(EntryDurability::FileSyncPersists);
    let img = crash_image(&trace, trace.len(), &Persistence::PowerLoss, &policy)
        .expect("power-loss image");
    let disk = MemoryVfs::new();
    for (path, bytes) in img.iter() {
        if let Some((parent, _)) = path.rsplit_once('/') {
            disk.create_dir_all(parent).unwrap();
        }
        let mut file = disk.open(path, VfsOpen::create_truncate()).unwrap();
        file.write_all(bytes).unwrap();
        file.sync_all().unwrap();
    }
    Wal::open(Arc::new(disk), "wal", 0)
        .expect("open power-loss image")
        .replay(0)
        .expect("replay")
        .iter()
        .map(|rec| rec.lsn)
        .collect()
}

/// An open adopts the active segment as unsynced on a durable VFS, so the
/// first rotation barriers it before any later frame can become durable.
#[test]
fn reopen_adopts_the_active_segment_unsynced_and_rotate_barriers_it() {
    let vfs = TraceVfs::new();
    {
        let mut wal = trace_wal(&vfs);
        wal.append_record(1, &[]).unwrap();
    }
    let mut wal = trace_wal(&vfs);
    assert!(!wal.is_synced(), "an open adopts the segment unsynced");
    let before = barrier_paths(&vfs).len();
    wal.rotate().unwrap();
    assert_eq!(
        &barrier_paths(&vfs)[before..],
        ["wal/00000001.log"],
        "the rotation barriers the adopted segment"
    );
}

/// An open adopts the active segment as unsynced on a durable VFS, so the
/// first sync barriers it.
#[test]
fn reopen_adopts_the_active_segment_unsynced_and_sync_barriers_it() {
    let vfs = TraceVfs::new();
    {
        let mut wal = trace_wal(&vfs);
        wal.append_record(1, &[]).unwrap();
    }
    let mut wal = trace_wal(&vfs);
    assert!(!wal.is_synced(), "an open adopts the segment unsynced");
    let before = barrier_paths(&vfs).len();
    wal.sync().unwrap();
    assert_eq!(&barrier_paths(&vfs)[before..], ["wal/00000001.log"]);
    assert!(wal.is_synced());
}

/// A relaxed rotation closes its segment without a barrier; the next barrier
/// covers the closed segment before the active one (INV-DUR-3(3)).
#[test]
fn relaxed_rotation_then_sync_barriers_the_closed_segment_before_the_active() {
    let vfs = TraceVfs::new();
    let mut wal = trace_wal(&vfs);
    wal.append_record(1, &[]).unwrap();
    wal.rotate_relaxed().unwrap();
    assert!(
        barrier_paths(&vfs).is_empty(),
        "a relaxed rotation issues no barrier"
    );
    wal.append_record(2, &[]).unwrap();
    wal.sync().unwrap();
    assert_eq!(
        barrier_paths(&vfs),
        ["wal/00000001.log", "wal/00000002.log"]
    );
    assert_eq!(recovered_lsns(&vfs), [1, 2]);
}

/// A segment a relaxed rotation closed while already synced is not barriered
/// again by the next barrier.
#[test]
fn relaxed_rotation_of_a_synced_segment_does_not_barrier_it_again() {
    let vfs = TraceVfs::new();
    let mut wal = trace_wal(&vfs);
    wal.append_record(1, &[]).unwrap();
    wal.sync().unwrap();
    wal.rotate_relaxed().unwrap();
    wal.append_record(2, &[]).unwrap();
    wal.sync().unwrap();
    assert_eq!(
        barrier_paths(&vfs),
        ["wal/00000001.log", "wal/00000002.log"]
    );
}

/// Recycling a closed segment that was never barriered removes it, so no
/// barrier is issued for it.
#[test]
fn relaxed_rotation_then_recycle_issues_no_barrier() {
    let vfs = TraceVfs::new();
    let mut wal = trace_wal(&vfs);
    wal.append_record(1, &[]).unwrap();
    wal.rotate_relaxed().unwrap();
    wal.recycle(1).unwrap();
    assert!(barrier_paths(&vfs).is_empty());
    wal.append_record(2, &[]).unwrap();
    wal.sync().unwrap();
    assert_eq!(barrier_paths(&vfs), ["wal/00000002.log"]);
}

/// A segment adopted as closed at open is barriered before the active one,
/// so the frames it holds become durable ahead of later ones.
#[test]
fn reopen_with_a_closed_segment_barriers_it_before_the_active() {
    let vfs = TraceVfs::new();
    {
        let mut wal = trace_wal(&vfs);
        wal.append_record(1, &[]).unwrap();
        wal.rotate().unwrap();
        wal.append_record(2, &[]).unwrap();
    }
    let mut wal = trace_wal(&vfs);
    let before = barrier_paths(&vfs).len();
    wal.append_record(3, &[]).unwrap();
    wal.sync().unwrap();
    assert_eq!(
        &barrier_paths(&vfs)[before..],
        ["wal/00000001.log", "wal/00000002.log"]
    );
    assert_eq!(recovered_lsns(&vfs), [1, 2, 3]);
}

/// A non-durable VFS has no barrier to issue, so an open keeps the active
/// segment synced.
#[test]
fn memory_open_stays_synced() {
    let vfs = Arc::new(MemoryVfs::new());
    let wal = Wal::open(vfs, "wal", 0).unwrap();
    assert!(wal.is_synced());
}

#[test]
fn records_after_limit_and_caught_up() {
    let (_dir, mut wal) = file_wal();
    append_n(&mut wal, 5);
    assert!(wal.records_after(0, 0).unwrap().is_empty());
    let page = wal.records_after(0, 2).unwrap();
    assert_eq!(page.iter().map(|r| r.lsn).collect::<Vec<_>>(), vec![1, 2]);
    let next = wal.records_after(2, 2).unwrap();
    assert_eq!(next.iter().map(|r| r.lsn).collect::<Vec<_>>(), vec![3, 4]);
    let last = wal.records_after(4, 8).unwrap();
    assert_eq!(last.iter().map(|r| r.lsn).collect::<Vec<_>>(), vec![5]);
    assert!(wal.records_after(5, 8).unwrap().is_empty());
    assert!(wal.records_after(99, 8).unwrap().is_empty());
}

#[test]
fn records_after_skips_closed_segments() {
    let (dir, mut wal) = file_wal();
    append_n(&mut wal, 4);
    wal.rotate().unwrap();
    append_n(&mut wal, 3);
    assert!(dir.path().join("00000001.log").exists());
    assert!(dir.path().join("00000002.log").exists());
    let tail = wal.records_after(4, 16).unwrap();
    assert_eq!(
        tail.iter().map(|r| r.lsn).collect::<Vec<_>>(),
        vec![5, 6, 7]
    );
    let mid = wal.records_after(2, 2).unwrap();
    assert_eq!(mid.iter().map(|r| r.lsn).collect::<Vec<_>>(), vec![3, 4]);
    let across = wal.records_after(3, 3).unwrap();
    assert_eq!(
        across.iter().map(|r| r.lsn).collect::<Vec<_>>(),
        vec![4, 5, 6]
    );
}

#[test]
fn records_after_hint_survives_rotate() {
    let (_dir, mut wal) = file_wal();
    append_n(&mut wal, 3);
    let first = wal.records_after(0, 3).unwrap();
    assert_eq!(first.last().map(|r| r.lsn), Some(3));
    wal.rotate().unwrap();
    append_n(&mut wal, 2);
    let next = wal.records_after(3, 16).unwrap();
    assert_eq!(next.iter().map(|r| r.lsn).collect::<Vec<_>>(), vec![4, 5]);
}

#[test]
fn records_after_after_recycle_of_hinted_segment() {
    let (dir, mut wal) = file_wal();
    append_n(&mut wal, 3);
    let first = wal.records_after(0, 3).unwrap();
    assert_eq!(first.last().map(|r| r.lsn), Some(3));
    let cut = wal.rotate().unwrap();
    append_n(&mut wal, 2);
    wal.recycle(cut).unwrap();
    assert!(!dir.path().join("00000001.log").exists());
    let rest = wal.records_after(3, 16).unwrap();
    assert_eq!(rest.iter().map(|r| r.lsn).collect::<Vec<_>>(), vec![4, 5]);
}

/// Durability barrier (ADR-0077), the one pin run for both VFS backends:
/// a synced record must survive the handle being dropped and the store
/// reopened, replaying intact — lsn, commit timestamp and ops. The bundle
/// arm runs the same assertion set as the file arm; only the backend
/// differs.
fn assert_synced_record_survives_reopen(open_store: impl Fn() -> Wal) {
    let ops = vec![RedoOp::DeleteNode { id: 7 }, RedoOp::DeleteRel { id: 9 }];
    {
        let mut wal = open_store();
        assert_eq!(wal.append_commit(42, &ops).unwrap(), 1);
        wal.sync().unwrap();
    } // handle closed here; only data flushed by the barrier can be replayed

    let reopened = open_store();
    assert_eq!(reopened.lsn, 1);
    let recs = reopened.replay(0).unwrap();
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].lsn, 1);
    assert_eq!(recs[0].commit_ts, 42);
    assert_eq!(recs[0].ops, ops);
}

#[test]
fn sync_preserves_record_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    assert_synced_record_survives_reopen(|| {
        Wal::open(Arc::new(NativeVfs::new(dir.path())), "", 0).unwrap()
    });
}

#[test]
fn bundle_sync_preserves_record_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("graph.rl");
    assert_synced_record_survives_reopen(|| {
        Wal::open(
            Arc::new(BundleVfs::open_or_create(&path).unwrap()),
            "wal",
            0,
        )
        .unwrap()
    });
}

#[test]
fn bundle_rotate_after_sync_does_not_add_a_second_barrier() {
    let (_dir, _vfs, mut wal) = bundle_wal();
    for i in 0..3 {
        wal.append_record(i + 1, &[]).unwrap();
    }
    assert_eq!(wal.barrier_calls, 0);
    wal.sync().unwrap();
    let after_sync = wal.barrier_calls;
    assert_eq!(after_sync, 1);
    wal.rotate().unwrap();
    assert_eq!(wal.barrier_calls, after_sync);
}

#[test]
fn bundle_recycle_deletes_virtual_segment() {
    let (_dir, vfs, mut wal) = bundle_wal();
    wal.append_commit(7, &[]).unwrap();
    let lsn = wal.rotate().unwrap();
    assert!(vfs.exists("wal/00000001.log").unwrap());
    assert!(vfs.exists("wal/00000002.log").unwrap());
    wal.recycle(lsn).unwrap();
    assert!(!vfs.exists("wal/00000001.log").unwrap());
    assert!(vfs.exists("wal/00000002.log").unwrap());
}

/// `sync` reports the barrier's elapsed time for the file backend and is
/// safe to call repeatedly (group commit syncs once per batch).
#[test]
fn file_sync_reports_timing() {
    let (_dir, mut wal) = file_wal();
    let stats = wal.append_commit_with_stats(1, &[]).unwrap();
    let again = wal.sync().unwrap();
    // A barrier with no new data is still legal and cheap; guard only
    // against a runaway (busy-wait / doubled barrier) in the hundreds of
    // seconds.
    assert!(
        stats.sync_ns < 600 * 1_000_000_000,
        "commit sync took {} ns",
        stats.sync_ns
    );
    assert!(again < 600 * 1_000_000_000, "sync took {again} ns");
}

#[test]
fn rotate_after_sync_does_not_add_a_second_barrier() {
    let (_dir, mut wal) = file_wal();
    // Group-commit appends: no barrier per record.
    for i in 0..3 {
        wal.append_record(i + 1, &[]).unwrap();
    }
    assert!(!wal.is_synced(), "appends leave the open segment unsynced");
    assert_eq!(wal.barrier_calls, 0);
    wal.sync().unwrap();
    assert!(wal.is_synced());
    let after_sync = wal.barrier_calls;
    assert_eq!(after_sync, 1, "the group's commit barrier");
    wal.rotate().unwrap();
    assert_eq!(
        wal.barrier_calls, after_sync,
        "rotate after sync must not issue a second barrier"
    );
    assert!(
        !wal.is_synced(),
        "the fresh segment's magic is not yet durable"
    );
}

/// A rotate with no intervening `sync` must still barrier: the
/// checkpoint/manual-rotate paths do not sync first, so the segment's
/// appended bytes must be flushed by the rotate itself.
#[test]
fn rotate_without_sync_still_barriers() {
    let (_dir, mut wal) = file_wal();
    wal.append_record(1, &[]).unwrap();
    assert_eq!(wal.barrier_calls, 0);
    wal.rotate().unwrap();
    assert_eq!(wal.barrier_calls, 1);
}

/// Regression pin: the in-process WAL has no stable storage behind it, so
/// `sync` must stay a free no-op reporting 0 ns.
#[test]
fn memory_sync_is_noop() {
    let mut wal = Wal::memory();
    let stats = wal
        .append_commit_with_stats(1, &[RedoOp::DeleteNode { id: 1 }])
        .unwrap();
    assert_eq!(stats.sync_ns, 0);
    assert_eq!(wal.sync().unwrap(), 0);
    assert_eq!(wal.sync().unwrap(), 0);
}

/// Regression pin for the Windows checkpoint failures (os error 5):
/// `recycle` must never delete a segment whose handle is still open.
/// POSIX can't observe that failure mode (unlink of an open file
/// succeeds), so pin the invariant directly: after `rotate`, no fd in
/// this process references the rotated-out segment.
#[cfg(target_os = "linux")]
#[test]
fn rotate_leaves_no_open_fd_on_closed_segment() {
    let (dir, mut wal) = file_wal();
    append_n(&mut wal, 3);
    let seg1 = std::fs::canonicalize(dir.path().join("00000001.log")).unwrap();
    let cut = wal.rotate().unwrap();
    let still_open: Vec<_> = std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|e| e.ok())
        .filter_map(|e| std::fs::read_link(e.path()).ok())
        .filter(|target| *target == seg1)
        .collect();
    assert!(
        still_open.is_empty(),
        "rotated segment still has open fds: {still_open:?}"
    );
    wal.recycle(cut).unwrap();
    assert!(!seg1.exists());
}

#[test]
fn readonly_segmentless_and_released_wal_transitions_hold_no_dummy_handles() {
    let source = Arc::new(MemoryVfs::new());
    let mut ro = Wal::open_readonly_checkpointed(
        Arc::clone(&source) as Arc<dyn Vfs>,
        "wal",
        7,
        Error::WAL_PAYLOAD_CAP_BYTES,
    )
    .unwrap();
    assert_eq!(ro.active_seg_id(), None);
    assert!(ro.follow_cursor().is_none());
    assert!(!ro.needs_sync());
    assert!(ro.append_record(1, &[]).is_err());
    assert!(ro.sync().is_err());
    assert!(ro.rotate().is_err());
    assert!(ro.recycle(7).is_err());
    assert!(matches!(ro.poll_follow(7).unwrap(), WalCatchUp::Idle));
    assert!(ro.records_after(0, 10).unwrap().is_empty());

    let cursor = WalCursor {
        lsn: 8,
        seg_id: 1,
        offset: MAGIC.len() as u64,
        commit_ts: 1,
    };
    ro.commit_follow_cursor(cursor).unwrap();
    assert_eq!(ro.active_seg_id(), Some(1));

    ro.release_source().unwrap();
    ro.release_source().unwrap();
    assert_eq!(ro.active_seg_id(), None);
    assert!(matches!(ro.poll_follow(8).unwrap(), WalCatchUp::Idle));
    assert!(ro.append_record(1, &[]).is_err());
    assert!(ro.commit_follow_cursor(cursor).is_err());
    assert!(ro.replay(0).is_err());
    assert!(ro.records_after(0, 10).is_err());
    assert!(ro.records_after(8, 10).unwrap().is_empty());

    let mut writable = Wal::memory();
    assert!(writable.commit_follow_cursor(cursor).is_err());
}
