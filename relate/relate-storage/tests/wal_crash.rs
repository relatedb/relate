//! Crash-consistency tests under strict POSIX (REL8-3880).
//!
//! Under strict POSIX (`EntryDurability::DirSyncOnly`), syncing a file does
//! NOT persist its parent directory entry. Every newly created WAL segment
//! must have its parent directory synced before acknowledging a commit or
//! barrier, otherwise acknowledged commits vanish on PowerLoss or produce
//! segment holes under DirOrder.

use std::sync::Arc;

use relate_engine_api::RedoOp;
use relate_storage::{MemoryVfs, Vfs, Wal};
use relate_test_support::crash_vfs::{
    crash_image, materialize_memory, persistence_choices, CrashPolicy, CrashVfs, EntryDurability,
    Persistence, PersistenceBound, VfsEvent,
};

fn node_op(id: i64) -> RedoOp {
    RedoOp::CreateNode {
        id,
        labels: Default::default(),
        properties: Default::default(),
    }
}

fn assert_crash_recovery(vfs: &CrashVfs, prefix: &str, expected_lsns: &[u64]) {
    let trace = vfs.trace();
    for policy in [
        CrashPolicy::pessimistic(EntryDurability::DirSyncOnly),
        CrashPolicy::pessimistic(EntryDurability::FileSyncPersists),
    ] {
        let bound = PersistenceBound::default();
        let choices = persistence_choices(&trace, trace.len(), &bound, &policy)
            .expect("persistence choices must enumerate");
        assert!(
            choices.contains(&Persistence::PowerLoss),
            "choices must include PowerLoss"
        );
        for choice in &choices {
            let img =
                crash_image(&trace, trace.len(), choice, &policy).expect("crash image must build");
            let mem = materialize_memory(&img).expect("materialize memory must succeed");
            let wal =
                Wal::open(mem, prefix, 0).expect("crash image must open cleanly without holes");
            let recs = wal.replay(0).expect("replay must succeed");
            let recovered_lsns: Vec<u64> = recs.iter().map(|r| r.lsn).collect();
            assert_eq!(
                recovered_lsns, expected_lsns,
                "under {choice:?} with policy {policy:?}: acknowledged commits must not vanish"
            );
        }
    }
}

#[test]
fn append_sync_persists_first_segment_under_strict_posix() {
    for prefix in ["wal", ""] {
        let inner = Arc::new(MemoryVfs::new());
        let vfs = CrashVfs::over(inner, true);
        let mut wal = Wal::open(Arc::<CrashVfs>::clone(&vfs), prefix, 0).unwrap();
        wal.append_commit(1, &[node_op(1)]).unwrap();
        assert_crash_recovery(&vfs, prefix, &[1]);
    }
}

#[test]
fn append_rotate_append_sync_persists_rotated_segment_under_strict_posix() {
    for prefix in ["wal", ""] {
        let inner = Arc::new(MemoryVfs::new());
        let vfs = CrashVfs::over(inner, true);
        let mut wal = Wal::open(Arc::<CrashVfs>::clone(&vfs), prefix, 0).unwrap();
        wal.append_commit(1, &[node_op(1)]).unwrap();
        wal.rotate().unwrap();
        wal.append_commit(2, &[node_op(2)]).unwrap();
        assert_crash_recovery(&vfs, prefix, &[1, 2]);
    }
}

#[test]
fn relaxed_rotate_syncs_dir_on_first_barrier_under_strict_posix() {
    for prefix in ["wal", ""] {
        let inner = Arc::new(MemoryVfs::new());
        let vfs = CrashVfs::over(inner, true);
        let mut wal = Wal::open(Arc::<CrashVfs>::clone(&vfs), prefix, 0).unwrap();
        wal.append_commit(1, &[node_op(1)]).unwrap();
        wal.rotate_relaxed().unwrap();
        wal.append_commit(2, &[node_op(2)]).unwrap();
        assert_crash_recovery(&vfs, prefix, &[1, 2]);
    }
}

#[test]
fn relaxed_rotate_followed_by_barrier_rotate_syncs_dir_under_strict_posix() {
    for prefix in ["wal", ""] {
        let inner = Arc::new(MemoryVfs::new());
        let vfs = CrashVfs::over(inner, true);
        let mut wal = Wal::open(Arc::<CrashVfs>::clone(&vfs), prefix, 0).unwrap();
        wal.append_commit(1, &[node_op(1)]).unwrap();
        wal.rotate_relaxed().unwrap();
        wal.append_record(2, &[node_op(2)]).unwrap();
        wal.rotate().unwrap();
        assert_crash_recovery(&vfs, prefix, &[1, 2]);
    }
}

#[test]
fn relaxed_rotate_followed_by_crash_reopen_append_sync_persists_under_strict_posix() {
    for prefix in ["wal", ""] {
        let inner = Arc::new(MemoryVfs::new());
        let vfs = CrashVfs::over(inner, true);
        {
            let mut wal = Wal::open(Arc::<CrashVfs>::clone(&vfs), prefix, 0).unwrap();
            wal.append_commit(1, &[node_op(1)]).unwrap();
            wal.rotate_relaxed().unwrap();
        }
        {
            let mut wal = Wal::open(Arc::<CrashVfs>::clone(&vfs), prefix, 0).unwrap();
            wal.append_commit(2, &[node_op(2)]).unwrap();
        }
        assert_crash_recovery(&vfs, prefix, &[1, 2]);
    }
}

/// Build the `Persistence::OutOfOrder` crash image where the last unsynced
/// write after `settled` persists while earlier unsynced writes read as zeros,
/// materialize it, and reopen the WAL.
fn open_out_of_order(vfs: &CrashVfs, settled: usize, policy: CrashPolicy) -> (Arc<dyn Vfs>, Wal) {
    let trace = vfs.trace();
    let last_write = trace
        .iter()
        .rposition(|event| matches!(event, VfsEvent::Write { .. }))
        .expect("the appends wrote");
    assert!(last_write >= settled);
    let img = crash_image(
        &trace,
        trace.len(),
        &Persistence::OutOfOrder { write: last_write },
        &policy,
    )
    .expect("out-of-order image");
    let reopened: Arc<dyn Vfs> = materialize_memory(&img).expect("materialize");
    let wal = Wal::open(Arc::clone(&reopened), "wal", 0).expect("recover out-of-order tail");
    (reopened, wal)
}

/// Out-of-order unsynced writeback (ADR-1025, ADR-1028): two unsynced appends
/// where the later write persisted while the earlier write reads as zeros.
/// Recovery must open cleanly, drop the zeroed commit and any commit after it,
/// never surface an unwritten commit, and allow subsequent commits.
#[test]
fn out_of_order_unsynced_appends_recover_empty_prefix() {
    let vfs = CrashVfs::over(Arc::new(MemoryVfs::new()), true);
    let mut wal = Wal::open(Arc::<CrashVfs>::clone(&vfs), "wal", 0).expect("open");
    let settled = vfs.trace().len();
    wal.append_record(1, &[node_op(1)]).expect("first append");
    wal.append_record(2, &[node_op(2)]).expect("second append");
    let (reopened, mut wal) = open_out_of_order(
        &vfs,
        settled,
        CrashPolicy::pessimistic(EntryDurability::FileSyncPersists),
    );
    assert_eq!(wal.lsn, 0);
    assert!(wal.replay(0).expect("replay").is_empty());

    // Subsequent commits and reopen work cleanly after the trim.
    wal.append_commit(3, &[node_op(3)])
        .expect("commit after recovery");
    drop(wal);
    let again = Wal::open(reopened, "wal", 0).expect("reopen after commit");
    let recs = again.replay(0).expect("replay");
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].lsn, 1);
}

/// Out-of-order unsynced writeback after a synced commit preserves the synced
/// prefix and drops the zeroed and later unsynced appends (ADR-1028).
#[test]
fn out_of_order_unsynced_appends_preserve_synced_prefix() {
    let vfs = CrashVfs::over(Arc::new(MemoryVfs::new()), true);
    let mut wal = Wal::open(Arc::<CrashVfs>::clone(&vfs), "wal", 0).expect("open");
    wal.append_commit(1, &[node_op(1)]).expect("synced commit");
    let settled = vfs.trace().len();
    wal.append_record(2, &[node_op(2)]).expect("unsynced 1");
    wal.append_record(3, &[node_op(3)]).expect("unsynced 2");
    let (_reopened, wal) = open_out_of_order(
        &vfs,
        settled,
        CrashPolicy::pessimistic(EntryDurability::DirSyncOnly),
    );
    let recs = wal.replay(0).expect("replay");
    let lsns: Vec<u64> = recs.iter().map(|r| r.lsn).collect();
    assert_eq!(lsns, vec![1]);
}
