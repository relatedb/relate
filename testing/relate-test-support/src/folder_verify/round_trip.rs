use std::collections::BTreeMap;
use std::sync::Arc;

use relate_core::tokens::WorkspaceCharge;
use relate_core::{CancelToken, Error};
use relate_executor::Graph;
use relate_model::folder_codec::CodecInfo;
use relate_storage::{
    atomic_write, check_folder_commit, checkpoint_with_lsn, open_store, MemoryVfs, NativeVfs,
    StoreTarget, Vfs, Wal,
};

use crate::crash_vfs::{CrashVfs, VfsEvent};
use crate::graph::signature;
use crate::vfs_snapshot::{clone_vfs, is_engine_path, snapshot_data_files};

use super::{commit_touch, open_target, run_checkpoint, FolderWorkload, PendingWriteSet};

#[derive(Clone, Copy, Debug)]
enum Backend {
    Memory,
    Native,
}

impl Backend {
    fn label(self) -> &'static str {
        match self {
            Self::Memory => "MemoryVfs",
            Self::Native => "NativeVfs",
        }
    }
}

struct BackendVfs {
    vfs: Arc<CrashVfs>,
    _guard: Option<tempfile::TempDir>,
}

fn open_backend(backend: Backend) -> BackendVfs {
    let (inner, guard): (Arc<dyn Vfs>, Option<tempfile::TempDir>) = match backend {
        Backend::Memory => (Arc::new(MemoryVfs::new()), None),
        Backend::Native => {
            let dir = tempfile::tempdir().expect("native tempdir");
            let vfs = Arc::new(NativeVfs::new(dir.path().to_path_buf()));
            (vfs, Some(dir))
        }
    };
    BackendVfs {
        vfs: CrashVfs::over(inner, true),
        _guard: guard,
    }
}

#[derive(Clone, Copy)]
enum WriteScope {
    Guarded,
    All,
}

impl WriteScope {
    fn includes(self, info: &CodecInfo, path: &str) -> bool {
        !is_engine_path(path)
            && match self {
                Self::All => true,
                Self::Guarded => !is_view_path(info, path),
            }
    }

    fn snapshot(self, vfs: &dyn Vfs, info: &CodecInfo) -> BTreeMap<String, Vec<u8>> {
        let mut files = snapshot_data_files(vfs);
        files.retain(|path, _| self.includes(info, path));
        files
    }
}

/// Verifies folder-codec round-trip fidelity: Memory+Native checkpoint-reload and WAL replay, idempotence, incremental parity, stable IDs, and commit-gate refusal.
pub fn assert_folder_round_trip(workload: &dyn FolderWorkload) {
    assert!(
        workload.mutation_count() >= 1,
        "FolderWorkload::mutation_count must be at least 1"
    );
    verify_backend(workload, Backend::Memory);
    verify_backend(workload, Backend::Native);
    verify_incremental_parity(workload);
    verify_commit_gate(workload);
}

fn is_view_path(info: &CodecInfo, path: &str) -> bool {
    let base = path.split_once(".tmp-").map_or(path, |(head, _)| head);
    info.is_view(base)
}

fn touches_data_file<'a>(
    event: &'a VfsEvent,
    info: &CodecInfo,
    scope: WriteScope,
) -> Option<&'a str> {
    let keep = |p: &str| scope.includes(info, p);
    match event {
        VfsEvent::Create { path }
        | VfsEvent::Write { path, .. }
        | VfsEvent::FileSync { path }
        | VfsEvent::Barrier { path }
        | VfsEvent::SetLen { path, .. }
        | VfsEvent::Remove { path }
        | VfsEvent::RemoveTree { path } => keep(path).then_some(path.as_str()),
        VfsEvent::Rename { from, to } => {
            if keep(to) {
                Some(to.as_str())
            } else if keep(from) {
                Some(from.as_str())
            } else {
                None
            }
        }
        VfsEvent::DirSync { .. } | VfsEvent::Mark(_) => None,
    }
}

fn assert_quiescent_checkpoint(
    vfs: &CrashVfs,
    target: &StoreTarget,
    graph: &Graph,
    wal: &mut Wal,
    info: &CodecInfo,
    scope: WriteScope,
    context: &str,
) {
    let before_files = scope.snapshot(vfs, info);
    let before_trace = vfs.trace().len();
    run_checkpoint(target, graph, wal);
    let trace = vfs.trace();
    let touched: Vec<&str> = trace[before_trace..]
        .iter()
        .filter_map(|event| touches_data_file(event, info, scope))
        .collect();
    assert!(
        touched.is_empty(),
        "{context}: expected zero data file writes, touched {touched:?}"
    );
    assert_eq!(
        scope.snapshot(vfs, info),
        before_files,
        "{context}: idempotent checkpoint altered data files"
    );
}

fn assert_idempotent_checkpoint(
    vfs: &CrashVfs,
    target: &StoreTarget,
    graph: &Graph,
    wal: &mut Wal,
    info: &CodecInfo,
    context: &str,
) {
    if info.view_file_names.is_empty() {
        assert_quiescent_checkpoint(vfs, target, graph, wal, info, WriteScope::All, context);
    } else {
        assert_quiescent_checkpoint(vfs, target, graph, wal, info, WriteScope::Guarded, context);
        assert_quiescent_checkpoint(
            vfs,
            target,
            graph,
            wal,
            info,
            WriteScope::All,
            &format!("{context} (views)"),
        );
    }
}

fn seed_vfs(vfs: &dyn Vfs, workload: &dyn FolderWorkload) {
    for (path, bytes) in workload.seed_files() {
        atomic_write(vfs, &path, &bytes)
            .unwrap_or_else(|e| panic!("seed file '{path}' failed: {e}"));
    }
}

fn verify_backend(workload: &dyn FolderWorkload, backend: Backend) {
    let label = backend.label();
    let store = open_backend(backend);
    let vfs = &store.vfs;
    seed_vfs(&**vfs, workload);

    let mut target = open_target(Arc::clone(vfs) as _, workload);
    let (mut graph, mut wal) = open_store::<Graph>(&target)
        .unwrap_or_else(|e| panic!("{label}: initial open failed: {e}"));
    let sig_initial = signature(&graph);

    run_checkpoint(&target, &graph, &mut wal);
    drop(wal);
    drop(graph);
    drop(target);

    target = open_target(Arc::clone(vfs) as _, workload);
    (graph, wal) = open_store::<Graph>(&target)
        .unwrap_or_else(|e| panic!("{label}: reload after initial checkpoint failed: {e}"));
    assert_eq!(
        signature(&graph),
        sig_initial,
        "{label}: initial checkpoint reload drifted from loaded state"
    );

    let codec_info = workload.codec().info().clone();
    assert_idempotent_checkpoint(
        vfs,
        &target,
        &graph,
        &mut wal,
        &codec_info,
        &format!("{label}: initial idempotent checkpoint"),
    );

    drop(wal);
    drop(graph);
    drop(target);
    target = open_target(Arc::clone(vfs) as _, workload);
    (graph, wal) = open_store::<Graph>(&target)
        .unwrap_or_else(|e| panic!("{label}: reload after idempotent checkpoint failed: {e}"));
    assert_eq!(
        signature(&graph),
        sig_initial,
        "{label}: state drifted after idempotent checkpoint"
    );

    for step in 0..workload.mutation_count() {
        let ops = workload.mutation_ops(step, &graph);
        assert!(
            !ops.is_empty(),
            "{label}: mutation step {step} produced empty ops"
        );
        let prev_next_node = graph.next_node_id();
        let prev_next_rel = graph.next_rel_id();
        let touch = commit_touch(&target, &graph, &ops);

        let commit_ts = graph.commit_ts() + 1;
        let expected_lsn = wal.lsn + 1;
        graph
            .apply_redo(ops.clone(), commit_ts)
            .unwrap_or_else(|e| panic!("{label}: step {step} apply_redo failed: {e}"));

        if let Some(touch) = touch {
            let open = target.folder().expect("folder open");
            let pending = PendingWriteSet::collect(&graph, &open.pending_with(&touch));
            let before_check = vfs.trace().len();
            check_folder_commit(
                &target,
                &pending.as_writes(),
                &CancelToken::new(),
                &mut WorkspaceCharge::empty(),
            )
            .unwrap_or_else(|e| {
                panic!("{label}: step {step} valid mutation refused by commit gate: {e}")
            });
            assert_eq!(
                vfs.trace().len(),
                before_check,
                "{label}: step {step} commit gate mutated VFS"
            );
            open.record(&touch, commit_ts);
        }

        wal.append_record(commit_ts, &ops)
            .unwrap_or_else(|e| panic!("{label}: step {step} wal append failed: {e}"));
        wal.sync()
            .unwrap_or_else(|e| panic!("{label}: step {step} wal sync failed: {e}"));

        assert!(
            graph.next_node_id() >= prev_next_node && graph.next_rel_id() >= prev_next_rel,
            "{label}: step {step} allocator counters regressed"
        );
        let sig_mutated = signature(&graph);

        drop(wal);
        drop(graph);
        drop(target);
        target = open_target(Arc::clone(vfs) as _, workload);
        (graph, wal) = open_store::<Graph>(&target)
            .unwrap_or_else(|e| panic!("{label}: step {step} WAL replay open failed: {e}"));
        assert_eq!(
            wal.lsn, expected_lsn,
            "{label}: step {step} WAL replay LSN mismatch"
        );
        assert_eq!(
            signature(&graph),
            sig_mutated,
            "{label}: step {step} WAL replay drifted from live state"
        );

        run_checkpoint(&target, &graph, &mut wal);

        drop(wal);
        drop(graph);
        drop(target);
        target = open_target(Arc::clone(vfs) as _, workload);
        (graph, wal) = open_store::<Graph>(&target)
            .unwrap_or_else(|e| panic!("{label}: step {step} checkpoint reload failed: {e}"));
        assert_eq!(
            signature(&graph),
            sig_mutated,
            "{label}: step {step} checkpoint reload drifted (properties, nodes, rels, or IDs)"
        );

        assert_idempotent_checkpoint(
            vfs,
            &target,
            &graph,
            &mut wal,
            &codec_info,
            &format!("{label}: step {step} idempotent checkpoint"),
        );
    }
}

fn verify_incremental_parity(workload: &dyn FolderWorkload) {
    let vfs_inc = Arc::new(MemoryVfs::new());
    seed_vfs(&*vfs_inc, workload);

    let target_inc = open_target(Arc::clone(&vfs_inc) as _, workload);
    let (graph_inc, mut wal_inc) =
        open_store::<Graph>(&target_inc).expect("incremental parity initial open");
    run_checkpoint(&target_inc, &graph_inc, &mut wal_inc);

    let vfs_full = clone_vfs(&*vfs_inc);
    let init_full_target = open_target(Arc::clone(&vfs_full) as _, workload);
    let (graph_full, mut wal_full) =
        open_store::<Graph>(&init_full_target).expect("full parity initial open");
    drop(init_full_target);

    for step in 0..workload.mutation_count() {
        let ops = workload.mutation_ops(step, &graph_inc);
        let touch = commit_touch(&target_inc, &graph_inc, &ops);

        let commit_ts = graph_inc.commit_ts() + 1;
        graph_inc
            .apply_redo(ops.clone(), commit_ts)
            .expect("incremental apply_redo");
        graph_full
            .apply_redo(ops.clone(), commit_ts)
            .expect("full apply_redo");
        if let Some(touch) = touch {
            target_inc
                .folder()
                .expect("folder open")
                .record(&touch, commit_ts);
        }
        wal_inc
            .append_record(commit_ts, &ops)
            .expect("inc wal append");
        wal_inc.sync().expect("inc wal sync");
        wal_full
            .append_record(commit_ts, &ops)
            .expect("full wal append");
        wal_full.sync().expect("full wal sync");

        run_checkpoint(&target_inc, &graph_inc, &mut wal_inc);

        let fresh_full_target = open_target(Arc::clone(&vfs_full) as _, workload);
        run_checkpoint(&fresh_full_target, &graph_full, &mut wal_full);

        let inc_files = snapshot_data_files(&*vfs_inc);
        let full_files = snapshot_data_files(&*vfs_full);
        assert_eq!(
            inc_files, full_files,
            "step {step}: incremental checkpoint files diverged from full checkpoint files"
        );

        let reopen_inc = open_target(Arc::clone(&vfs_inc) as _, workload);
        let (reloaded_inc, _) = open_store::<Graph>(&reopen_inc).expect("reopen incremental store");
        let reopen_full = open_target(Arc::clone(&vfs_full) as _, workload);
        let (reloaded_full, _) = open_store::<Graph>(&reopen_full).expect("reopen full store");

        let expected = signature(&graph_inc);
        assert_eq!(
            signature(&reloaded_inc),
            expected,
            "step {step}: incremental reload diverged from expected graph"
        );
        assert_eq!(
            signature(&reloaded_full),
            expected,
            "step {step}: full reload diverged from expected graph"
        );
    }
}

fn verify_commit_gate(workload: &dyn FolderWorkload) {
    let store = open_backend(Backend::Memory);
    let vfs = &store.vfs;
    seed_vfs(&**vfs, workload);

    let target = open_target(Arc::clone(vfs) as _, workload);
    let (graph, mut wal) = open_store::<Graph>(&target).expect("commit gate open");
    run_checkpoint(&target, &graph, &mut wal);

    let Some(bad_ops) = workload.rejected_mutation(&graph) else {
        return;
    };
    let sig_before = signature(&graph);
    let files_before = snapshot_data_files(&**vfs);
    let touch = commit_touch(&target, &graph, &bad_ops);

    let commit_ts = graph.commit_ts() + 1;
    let next_lsn = wal.lsn + 1;
    graph
        .apply_redo(bad_ops, commit_ts)
        .expect("apply rejected mutation in memory");

    let (gate, err) = if let Some(touch) = touch {
        let open = target.folder().expect("folder open");
        let pending = PendingWriteSet::collect(&graph, &open.pending_with(&touch));
        let before_check = vfs.trace().len();
        let err = check_folder_commit(
            &target,
            &pending.as_writes(),
            &CancelToken::new(),
            &mut WorkspaceCharge::empty(),
        )
        .expect_err("commit gate must refuse rejected_mutation");
        assert_eq!(
            vfs.trace().len(),
            before_check,
            "commit gate refusal must not write to VFS"
        );
        ("commit gate", err)
    } else {
        let err = checkpoint_with_lsn(&target, &graph, next_lsn, None)
            .expect_err("checkpoint must refuse rejected_mutation");
        ("checkpoint", err)
    };
    assert!(
        matches!(err, Error::CodecRefused { .. }),
        "{gate} must return Error::CodecRefused, got {err:?}"
    );
    assert_eq!(
        snapshot_data_files(&**vfs),
        files_before,
        "refused {gate} must leave data files intact"
    );
    drop(wal);
    drop(graph);
    drop(target);
    let reopen = open_target(Arc::clone(vfs) as _, workload);
    let (reloaded, _) = open_store::<Graph>(&reopen).expect("reopen after refusal");
    assert_eq!(
        signature(&reloaded),
        sig_before,
        "refused {gate} must not alter recoverable graph"
    );
}
