//! Crash-recovery tests for the JSON snapshot codec (REL8-3882).
//!
//! Verifies that `graph.json` carries its own `checkpoint_lsn` and `commit_ts`
//! atomically with its graph body, so crashes between `graph.json` publication
//! and `manifest.json` publication leave the store consistently recoverable
//! across all persistence choices without WAL replay timestamp regression errors.

use std::collections::BTreeMap;
use std::sync::Arc;

use relate_core::Value;
use relate_executor::{Graph, RedoOp};
use relate_storage::{
    checkpoint_at, open_store, open_store_readonly, MemoryVfs, OpenMode, SnapshotCodecKind,
    StoreTarget,
};
use relate_test_support::crash_vfs::{
    crash_image, crash_points, materialize_memory, persistence_choices, CrashPolicy, CrashVfs,
    DirOrderBound, EntryDurability, PersistenceBound, VfsEvent,
};

fn make_node_op(id: i64, name: &str) -> RedoOp {
    RedoOp::create_node(
        id,
        vec!["Person".into()],
        BTreeMap::from([("name".into(), Value::String(name.into()))]),
    )
}

#[test]
fn append_a_checkpoint_across_all_crash_images_and_policies() {
    let inner = Arc::new(MemoryVfs::new());
    let vfs = CrashVfs::over(inner, true);
    let target = StoreTarget::from_vfs_with_codec(vfs.clone(), SnapshotCodecKind::Json).unwrap();

    let (graph, mut wal) = open_store::<Graph>(&target).unwrap();
    let op_a = make_node_op(1, "Alice");
    wal.append_commit(100, std::slice::from_ref(&op_a)).unwrap();
    graph.apply_redo(vec![op_a], 100).unwrap();

    checkpoint_at(&target, &graph, 1, 100, None, &[]).unwrap();

    let trace = vfs.trace();
    let bound = PersistenceBound {
        torn: true,
        dir_order: DirOrderBound::RenamesOnly,
        zero_fill: false,
    };

    let policies = [
        CrashPolicy::default(), // strict POSIX (DirSyncOnly)
        CrashPolicy::pessimistic(EntryDurability::FileSyncPersists),
    ];

    // Find the specific point right after graph.json rename and dir-sync,
    // before manifest.json rename.
    let mut after_graph_rename = None;
    for (idx, event) in trace.iter().enumerate() {
        if let VfsEvent::Rename { to, .. } = event {
            if to == "graph.json" {
                let mut pt = idx + 1;
                if let Some(VfsEvent::DirSync { .. }) = trace.get(pt) {
                    pt += 1;
                }
                after_graph_rename = Some(pt);
                break;
            }
        }
    }
    let graph_rename_point = after_graph_rename.expect("trace must contain graph.json rename");

    for policy in &policies {
        // Test the dedicated boundary crash point (graph.json exists, manifest.json absent)
        let choices = persistence_choices(&trace, graph_rename_point, &bound, policy).unwrap();
        for choice in &choices {
            let image = crash_image(&trace, graph_rename_point, choice, policy).unwrap();
            if image.file("graph.json").is_some() && image.file("manifest.json").is_none() {
                let reopened_vfs = materialize_memory(&image).unwrap();
                let reopened_target =
                    StoreTarget::from_vfs_with_codec(reopened_vfs.clone(), SnapshotCodecKind::Json)
                        .unwrap();

                // Both writable and read-only opens must succeed
                let (reopened_graph, mut reopened_wal) = open_store::<Graph>(&reopened_target)
                    .expect("open_store after graph.json rename");
                assert_eq!(reopened_graph.commit_ts(), 100);
                assert_eq!(reopened_graph.live_node_count(), 1);
                assert_eq!(
                    reopened_graph.node(1).unwrap().properties()["name"],
                    Value::String("Alice".into())
                );

                // New commit advances cleanly without timestamp error
                let op_b = make_node_op(2, "Bob");
                reopened_wal
                    .append_commit(101, std::slice::from_ref(&op_b))
                    .unwrap();
                reopened_graph.apply_redo(vec![op_b], 101).unwrap();

                let ro_target = StoreTarget::from_vfs_with_codec_opening(
                    reopened_vfs,
                    SnapshotCodecKind::Json,
                    OpenMode::ReadOnly,
                    None,
                )
                .unwrap();
                let (ro_graph, _ro_wal) = open_store_readonly::<Graph>(&ro_target)
                    .expect("open_store_readonly after graph.json rename");
                assert_eq!(ro_graph.live_node_count(), 2);
            }
        }

        // Test across all crash points and choices
        for point in crash_points(&trace) {
            let choices = persistence_choices(&trace, point, &bound, policy).unwrap();
            for choice in choices {
                let image = crash_image(&trace, point, &choice, policy).unwrap();
                let reopened_vfs = materialize_memory(&image).unwrap();
                let reopened_target =
                    StoreTarget::from_vfs_with_codec(reopened_vfs, SnapshotCodecKind::Json)
                        .unwrap();

                if let Ok((reopened_graph, mut reopened_wal)) =
                    open_store::<Graph>(&reopened_target)
                {
                    let ts = reopened_graph.commit_ts();
                    assert!(ts == 0 || ts == 100, "commit_ts must be 0 or 100, got {ts}");
                    if reopened_graph.node(1).is_some() {
                        assert_eq!(ts, 100);
                    }
                    // Advancing from reopened state must not fail with timestamp errors
                    let next_ts = ts.max(100) + 1;
                    let op_next = make_node_op(3, "Next");
                    reopened_wal
                        .append_commit(next_ts, std::slice::from_ref(&op_next))
                        .unwrap();
                    reopened_graph.apply_redo(vec![op_next], next_ts).unwrap();
                }
            }
        }
    }
}

#[test]
fn second_checkpoint_crash_between_graph_json_and_manifest_json() {
    let inner = Arc::new(MemoryVfs::new());
    let vfs = CrashVfs::over(inner, true);
    let target = StoreTarget::from_vfs_with_codec(vfs.clone(), SnapshotCodecKind::Json).unwrap();

    // Initial commit and first checkpoint
    let (graph, mut wal) = open_store::<Graph>(&target).unwrap();
    let op_a = make_node_op(1, "Alice");
    wal.append_commit(100, std::slice::from_ref(&op_a)).unwrap();
    graph.apply_redo(vec![op_a], 100).unwrap();
    checkpoint_at(&target, &graph, 1, 100, None, &[]).unwrap();

    // Second commit
    let op_b = make_node_op(2, "Bob");
    wal.append_commit(200, std::slice::from_ref(&op_b)).unwrap();
    graph.apply_redo(vec![op_b], 200).unwrap();

    let trace_before_cp2 = vfs.trace().len();
    checkpoint_at(&target, &graph, 2, 200, None, &[]).unwrap();
    let trace = vfs.trace();

    // Locate the second graph.json rename and dirsync
    let mut cp2_after_graph_rename = None;
    for (idx, event) in trace.iter().enumerate().skip(trace_before_cp2) {
        if let VfsEvent::Rename { to, .. } = event {
            if to == "graph.json" {
                let mut pt = idx + 1;
                if let Some(VfsEvent::DirSync { .. }) = trace.get(pt) {
                    pt += 1;
                }
                cp2_after_graph_rename = Some(pt);
                break;
            }
        }
    }
    let crash_pt = cp2_after_graph_rename.expect("must find second graph.json rename");

    let bound = PersistenceBound::default();
    let policy = CrashPolicy::default();
    let choices = persistence_choices(&trace, crash_pt, &bound, &policy).unwrap();

    if let Some(choice) = choices.into_iter().next() {
        let image = crash_image(&trace, crash_pt, &choice, &policy).unwrap();
        // Check that graph.json carries commit 2 while manifest.json still carries commit 1
        let graph_raw = image.file("graph.json").expect("graph.json must exist");
        let manifest_raw = image
            .file("manifest.json")
            .expect("manifest.json from cp1 must exist");

        let graph_val: serde_json::Value = serde_json::from_slice(graph_raw).unwrap();
        let manifest_val: serde_json::Value = serde_json::from_slice(manifest_raw).unwrap();

        // graph.json has the updated cut, manifest.json has stale cut
        assert_eq!(graph_val["checkpoint_lsn"], 2);
        assert_eq!(graph_val["commit_ts"], 200);
        assert_eq!(manifest_val["checkpoint_lsn"], 1);
        assert_eq!(manifest_val["commit_ts"], 100);

        let reopened_vfs = materialize_memory(&image).unwrap();
        let reopened_target =
            StoreTarget::from_vfs_with_codec(reopened_vfs.clone(), SnapshotCodecKind::Json)
                .unwrap();

        // Reopen must succeed WITHOUT "WAL commit timestamp 200 must advance past 200" error
        let (reopened_graph, mut reopened_wal) =
            open_store::<Graph>(&reopened_target).expect("open_store with skewed manifest");
        assert_eq!(reopened_graph.commit_ts(), 200);
        assert_eq!(reopened_graph.live_node_count(), 2);
        assert_eq!(
            reopened_graph.node(1).unwrap().properties()["name"],
            Value::String("Alice".into())
        );
        assert_eq!(
            reopened_graph.node(2).unwrap().properties()["name"],
            Value::String("Bob".into())
        );
        assert_eq!(reopened_wal.lsn, 2);

        // Read-only open must also succeed stably
        let ro_target = StoreTarget::from_vfs_with_codec_opening(
            reopened_vfs,
            SnapshotCodecKind::Json,
            OpenMode::ReadOnly,
            None,
        )
        .unwrap();
        let (ro_graph, _ro_wal) = open_store_readonly::<Graph>(&ro_target).unwrap();
        assert_eq!(ro_graph.commit_ts(), 200);
        assert_eq!(ro_graph.live_node_count(), 2);

        // Future commit advances without error
        let op_c = make_node_op(3, "Charlie");
        reopened_wal
            .append_commit(201, std::slice::from_ref(&op_c))
            .unwrap();
        reopened_graph.apply_redo(vec![op_c], 201).unwrap();
        assert_eq!(reopened_graph.live_node_count(), 3);
    }
}

#[test]
fn legacy_graph_json_without_checkpoint_lsn_falls_back_to_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap();
    let store =
        relate_storage::parse_uri_with_options(uri, None, Some(SnapshotCodecKind::Json)).unwrap();

    let (graph, mut wal) = open_store::<Graph>(&store).unwrap();
    let op_a = make_node_op(1, "Alice");
    wal.append_commit(100, std::slice::from_ref(&op_a)).unwrap();
    graph.apply_redo(vec![op_a], 100).unwrap();
    checkpoint_at(&store, &graph, 1, 100, None, &[]).unwrap();

    let op_b = make_node_op(2, "Bob");
    wal.append_commit(200, std::slice::from_ref(&op_b)).unwrap();
    graph.apply_redo(vec![op_b], 200).unwrap();

    // Strip checkpoint_lsn and commit_ts from graph.json to simulate legacy store
    let graph_path = dir.path().join("graph.json");
    let raw = std::fs::read(&graph_path).unwrap();
    let mut val: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    val.as_object_mut().unwrap().remove("checkpoint_lsn");
    val.as_object_mut().unwrap().remove("commit_ts");
    std::fs::write(&graph_path, serde_json::to_vec(&val).unwrap()).unwrap();

    let raw_recheck = std::fs::read(&graph_path).unwrap();
    let val_recheck: serde_json::Value = serde_json::from_slice(&raw_recheck).unwrap();
    assert!(val_recheck.get("checkpoint_lsn").is_none());
    assert!(val_recheck.get("commit_ts").is_none());

    // Reopening must fall back to manifest.json's checkpoint_lsn=1, commit_ts=100,
    // and replay commit 2 from WAL.
    let (reopened_graph, _wal) = open_store::<Graph>(&store).expect("legacy open");
    assert_eq!(reopened_graph.commit_ts(), 200);
    assert_eq!(reopened_graph.live_node_count(), 2);
    assert_eq!(
        reopened_graph.node(1).unwrap().properties()["name"],
        Value::String("Alice".into())
    );
    assert_eq!(
        reopened_graph.node(2).unwrap().properties()["name"],
        Value::String("Bob".into())
    );
}
