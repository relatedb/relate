use std::collections::BTreeSet;
use std::sync::Arc;

use relate_core::{Node, Relationship};
use relate_engine_api::RedoOp;
use relate_executor::Graph;
use relate_model::folder_codec::FolderCodec;
use relate_storage::{
    checkpoint_with_lsn, CodecOpenConfig, FolderOpen, FolderTouch, OpenMode, PendingWrites,
    SnapshotCodecKind, StoreTarget, Vfs, Wal,
};

mod crash;
mod round_trip;
mod synthetic;

pub use crash::assert_folder_crash_recovery;
pub use round_trip::assert_folder_round_trip;
pub use synthetic::SyntheticJsonCodec;

/// Store-relative path of the folder checkpoint journal's commit intent.
pub const JOURNAL_INTENT: &str = ".relate/checkpoint-journal/intent.json";

pub(super) const SIDECAR_MANIFEST: &str = SnapshotCodecKind::Folder.checkpoint_image();
pub(super) const WAL_DIR: &str = SnapshotCodecKind::Folder.wal_dir();
const VFS_WAL_DIR: &str = SnapshotCodecKind::Json.wal_dir();

/// Folder-backed storage codec kind opened by a [`FolderWorkload`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkloadKind {
    Folder,
    Markdown,
}

/// Workload contract driving round-trip fidelity and CrashVfs recovery checks for a `FolderCodec`.
pub trait FolderWorkload {
    /// Folder-backed codec kind opened for this workload; defaults to [`WorkloadKind::Folder`].
    fn kind(&self) -> WorkloadKind {
        WorkloadKind::Folder
    }

    /// Constructs a fresh codec instance for one store open.
    fn codec(&self) -> Arc<dyn FolderCodec>;

    /// Initial folder files seeded durably before the first store open.
    fn seed_files(&self) -> Vec<(String, Vec<u8>)>;

    /// Number of valid mutation steps defined by this workload (must be at least 1).
    fn mutation_count(&self) -> usize {
        2
    }

    /// Valid redo operations for `step` (`0..self.mutation_count()`) over `graph`.
    fn mutation_ops(&self, step: usize, graph: &Graph) -> Vec<RedoOp>;

    /// Optional invalid redo operations that the codec must refuse at its refusal point.
    fn rejected_mutation(&self, _graph: &Graph) -> Option<Vec<RedoOp>> {
        None
    }
}

pub(super) fn is_wal_segment(path: &str) -> bool {
    let under_dir = |dir: &str| {
        path.strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
    };
    path.ends_with(".log") && (under_dir(WAL_DIR) || under_dir(VFS_WAL_DIR))
}

pub(super) fn open_target(vfs: Arc<dyn Vfs>, workload: &dyn FolderWorkload) -> StoreTarget {
    match workload.kind() {
        WorkloadKind::Markdown => {
            StoreTarget::from_vfs_with_codec(vfs, SnapshotCodecKind::Markdown)
                .expect("markdown store target")
        }
        WorkloadKind::Folder => StoreTarget::from_vfs_with_codec_opening(
            vfs,
            SnapshotCodecKind::Folder,
            OpenMode::OpenOrCreate,
            Some(CodecOpenConfig::Folder(FolderOpen::new(workload.codec()))),
        )
        .expect("folder store target"),
    }
}

pub(super) fn commit_touch(
    target: &StoreTarget,
    graph: &Graph,
    ops: &[RedoOp],
) -> Option<FolderTouch> {
    let open = target.folder()?;
    if !open.checks_commits() {
        return None;
    }
    let ts = graph.commit_ts();
    Some(
        FolderTouch::of(ops, |id| graph.rel_at(id, ts).map(|r| (r.start, r.end)))
            .expect("folder commit touch"),
    )
}

pub(super) struct PendingWriteSet {
    nodes: Vec<Node>,
    rels: Vec<Relationship>,
    deleted: Vec<i64>,
}

impl PendingWriteSet {
    pub(super) fn collect(graph: &Graph, ids: &BTreeSet<i64>) -> Self {
        let ts = graph.commit_ts();
        let (live, deleted): (Vec<i64>, Vec<i64>) = ids
            .iter()
            .copied()
            .partition(|id| graph.node_at(*id, ts).is_some());
        let live_set: BTreeSet<i64> = live.iter().copied().collect();
        let nodes = live
            .iter()
            .map(|id| graph.node_at(*id, ts).expect("live node"))
            .collect();
        let rels = graph
            .all_rel_ids_at(ts)
            .into_iter()
            .map(|id| graph.rel_at(id, ts).expect("live rel"))
            .filter(|rel| live_set.contains(&rel.start) || live_set.contains(&rel.end))
            .collect();
        Self {
            nodes,
            rels,
            deleted,
        }
    }

    pub(super) fn as_writes(&self) -> PendingWrites<'_> {
        PendingWrites {
            nodes: &self.nodes,
            rels: &self.rels,
            deleted: &self.deleted,
        }
    }
}

pub(super) fn run_checkpoint(target: &StoreTarget, graph: &Graph, wal: &mut Wal) {
    wal.rotate().expect("rotate wal before checkpoint");
    let (pin, _) = wal.checkpoint_pin();
    checkpoint_with_lsn(target, graph, pin, None).expect("checkpoint");
    wal.recycle(pin).expect("recycle wal after checkpoint");
}
