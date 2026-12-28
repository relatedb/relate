//! The `:memory:` recycle-only checkpoints (ADR-0105, ADR-1048): a private
//! `:memory:` store writes no snapshot — its automatic checkpoints only
//! recycle closed WAL segments. A store on a caller-supplied VFS dumps
//! before it recycles, durable or not, so a reopen keeps every acknowledged
//! row. Split from `dump_concurrency.rs` (one theme per module).

use super::*;

use relate_storage::{MemoryVfs, Vfs};
use std::sync::Arc;

fn memory_wal_segments(db: &Database) -> Vec<String> {
    let mut names = db.shared().store.vfs().list_dir("wal").unwrap();
    names.sort();
    names
}

fn assert_checkpoint_idle(shared: &Shared) {
    let state = shared.checkpoint_busy.lock().unwrap();
    assert!(!state.busy);
}

/// No timer, so only the checkpoint under test runs.
fn no_timer() -> OpenOptions {
    OpenOptions {
        checkpoint_interval: Some(Duration::ZERO),
        ..OpenOptions::default()
    }
}

/// The caller-supplied VFS store the dump-before-recycle tests reopen.
fn shared_memory_vfs() -> (Arc<dyn Vfs>, OpenOptions) {
    (Arc::new(MemoryVfs::new()), no_timer())
}

fn assert_memory_row_survives_reopen(vfs: Arc<dyn Vfs>, opts: OpenOptions) {
    assert_eq!(reopened_count(vfs, opts, Nodes::Labelled("Kept")), 1);
}

#[test]
fn memory_rotation_checkpoint_recycles_without_snapshot() {
    let db = Database::open_with(":memory:", no_timer()).unwrap();
    // Empty replicated commits reach the WAL's commit threshold cheaply,
    // closing the first segment; its recycle-only checkpoint deletes it.
    let rotated = (1..=50_000u64).any(|commit_ts| {
        advance_wal(&db, commit_ts);
        memory_wal_segments(&db).iter().any(|n| n == "00000002.log")
    });
    assert!(rotated, "WAL never rotated");
    // A row committed into the open segment is never checkpointed: the
    // recycle-only checkpoint recycles the closed segments without rotating
    // the open one into the recycle.
    db.connect().unwrap().query("CREATE (:Kept)").unwrap();
    let shared = db.shared();
    schedule_checkpoint(&shared);
    assert_checkpoint_idle(&shared);
    assert!(!shared.wal.lock().unwrap().has_closed_segments());
    assert_eq!(memory_wal_segments(&db), vec!["00000002.log".to_string()]);
    assert_eq!(db.snapshot_data_bytes().unwrap(), 0);
}

#[test]
fn memory_automatic_checkpoint_recycles_without_snapshot() {
    let db = Database::open_with(":memory:", no_timer()).unwrap();
    db.connect().unwrap().query("CREATE (:Kept)").unwrap();
    let shared = db.shared();
    checkpoint_with(&shared, Trigger::Timed).unwrap();
    assert_checkpoint_idle(&shared);
    assert!(!shared.wal.lock().unwrap().has_closed_segments());
    assert_eq!(memory_wal_segments(&db), vec!["00000001.log".to_string()]);
    assert_eq!(db.snapshot_data_bytes().unwrap(), 0);
}

/// A caller-supplied VFS is reopenable, so its automatic checkpoint dumps
/// before it recycles (ADR-1048): the snapshot exists and a reopen keeps
/// the row even after the WAL segments are gone.
#[test]
fn a_caller_supplied_memory_vfs_dumps_on_an_automatic_checkpoint() {
    let (vfs, opts) = shared_memory_vfs();
    let db = Database::open_vfs(Arc::clone(&vfs), opts.clone()).unwrap();
    db.connect().unwrap().query("CREATE (:Kept)").unwrap();
    let shared = db.shared();
    checkpoint_with(&shared, Trigger::Timed).unwrap();
    assert_checkpoint_idle(&shared);
    assert!(db.snapshot_data_bytes().unwrap() > 0);
    db.leak_without_checkpoint();
    assert_memory_row_survives_reopen(vfs, opts);
}

/// The ADR-0646 no-op skip covers a caller-supplied VFS too: once its snapshot
/// is published and the WAL is clean, an automatic checkpoint writes nothing,
/// so an idle store does not rewrite its whole image on every timer tick.
#[test]
fn an_idle_caller_supplied_memory_vfs_skips_an_automatic_checkpoint() {
    let (vfs, opts) = shared_memory_vfs();
    let db = Database::open_vfs(Arc::clone(&vfs), opts).unwrap();
    db.connect().unwrap().query("CREATE (:Kept)").unwrap();
    let shared = db.shared();
    checkpoint_with(&shared, Trigger::Timed).unwrap();
    assert!(shared.checkpoint_busy.lock().unwrap().last.take().is_some());
    checkpoint_with(&shared, Trigger::Timed).unwrap();
    assert!(
        shared.checkpoint_busy.lock().unwrap().last.is_none(),
        "a clean WAL over a published snapshot has nothing to publish"
    );
}
