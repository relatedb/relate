//! The system under test and the model's own record of what it did.
//!
//! [`Run`] drives a real [`Wal`] and the real checkpoint publication over a
//! [`CrashVfs`]. Alongside the VFS trace it keeps a [`Model`]: the commits,
//! the byte writes each commit frame made, and the manifest bytes each
//! checkpoint published. The oracles read the model and the trace; they never
//! run the WAL scanner to learn what a crash image should recover to.

use std::collections::BTreeMap;
use std::sync::Arc;

use relate_core::{PropertyMap, Value};
use relate_executor::{Graph, RedoOp};
use relate_storage::{
    checkpoint_with_lsn, open_store, MemoryVfs, SnapshotCodecKind, StoreTarget, Vfs, Wal,
};
use relate_test_support::crash_vfs::{
    crash_image, Annotation, CrashImage, CrashPolicy, CrashVfs, EntryDurability, Persistence,
    VfsEvent,
};

use crate::state_support::state_json;

/// The policy a kill image is built under: syncing a file persists its entry.
pub const KILL_POLICY: CrashPolicy = CrashPolicy::pessimistic(EntryDurability::FileSyncPersists);

/// The image a kill of `vfs` leaves right now.
pub fn kill_image(vfs: &CrashVfs) -> CrashImage {
    let trace = vfs.trace();
    crash_image(&trace, trace.len(), &Persistence::Kill, &KILL_POLICY).expect("kill image")
}

/// Declares [`Step`] and [`ALPHABET`] from one variant list, so a new step
/// cannot be left out of the enumeration.
macro_rules! steps {
    ($($(#[$doc:meta])* $variant:ident),+ $(,)?) => {
        /// The finite transition alphabet the exhaustive driver enumerates.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Step {
            $($(#[$doc])* $variant,)+
        }

        /// Every step, in the order the driver enumerates.
        pub const ALPHABET: &[Step] = &[$(Step::$variant),+];
    };
}

steps! {
    /// Append commit shape A (one node), no barrier.
    AppendA,
    /// Append commit shape B (two nodes, a relationship, a property), no barrier.
    AppendB,
    /// The durability barrier on the active segment (stands in for a group sync).
    Sync,
    /// `Wal::rotate`: barrier the old segment, sync the new magic.
    Rotate,
    /// `Wal::rotate_relaxed`: the Snapshot-mode rotation, no barrier at all.
    RotateRelaxed,
    /// The checkpoint publication: rotate, pin, dump, recycle.
    Checkpoint,
    /// Drop the handle and run the recovery open on the live store.
    Restart,
}

/// The shape of one appended commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    /// One node.
    A,
    /// Two nodes, a relationship, a property.
    B,
}

/// One commit: its LSN, its ops, and the bytes its frame wrote as the trace
/// recorded them.
#[derive(Clone, Debug)]
pub struct Commit {
    pub lsn: u64,
    pub ops: Vec<RedoOp>,
    /// `(path, offset, bytes)` of every write the append made.
    pub writes: Vec<(String, u64, Vec<u8>)>,
    /// Trace length right after the append returned.
    pub end_idx: usize,
}

impl Commit {
    /// The one segment path the frame lives in.
    pub fn path(&self) -> &str {
        &self.writes.first().expect("an append writes bytes").0
    }

    /// Whether every byte the frame wrote is present in `img`.
    pub fn complete_in(&self, img: &CrashImage) -> bool {
        self.writes.iter().all(|(path, off, data)| {
            img.file(path).is_some_and(|bytes| {
                let (start, end) = (*off as usize, *off as usize + data.len());
                bytes.len() >= end && &bytes[start..end] == data.as_slice()
            })
        })
    }
}

/// The model's record of a run.
#[derive(Clone, Debug, Default)]
pub struct Model {
    pub commits: Vec<Commit>,
    /// `(manifest path, manifest bytes, checkpoint LSN)` per publication.
    pub manifests: Vec<(String, Vec<u8>, u64)>,
    /// `(graph.json bytes, checkpoint LSN)` per JSON-codec publication.
    pub graph_json: Vec<(Vec<u8>, u64)>,
    /// Trace length at the start of each live restart's open.
    pub restarts: Vec<usize>,
}

impl Model {
    /// `c(I)`: the checkpoint LSN of the manifest in `img`, from the bytes the
    /// model recorded each publication writing. An image holding manifest
    /// bytes no checkpoint published is an error, never a guessed LSN.
    pub fn checkpoint_lsn(&self, img: &CrashImage) -> Result<u64, String> {
        if let Some(graph) = img.file("graph.json") {
            return self
                .graph_json
                .iter()
                .rev()
                .find(|(recorded, _)| recorded.as_slice() == graph)
                .map(|(_, lsn)| *lsn)
                .ok_or_else(|| "graph.json holds bytes no checkpoint published".to_string());
        }
        let Some(path) = self.manifests.first().map(|(p, _, _)| p.as_str()) else {
            // No checkpoint was recorded: an image holding a manifest anyway
            // holds bytes no checkpoint published, never checkpoint LSN 0.
            return match img.iter().find(|(path, _)| path.ends_with("manifest.json")) {
                Some((path, _)) => Err(format!(
                    "manifest {path} holds bytes no checkpoint published"
                )),
                None => Ok(0),
            };
        };
        match img.file(path) {
            None => Ok(0),
            Some(bytes) => self
                .manifests
                .iter()
                .find(|(_, recorded, _)| recorded == bytes)
                .map(|(_, _, lsn)| *lsn)
                .ok_or_else(|| format!("manifest {path} holds bytes no checkpoint published")),
        }
    }

    /// The canonical state of the first `upto` commits, built from the ops
    /// alone (no WAL, no snapshot, no scanner).
    pub fn prefix_graph(&self, upto: u64) -> Graph {
        let graph = Graph::default();
        for commit in self.commits.iter().filter(|c| c.lsn <= upto) {
            graph
                .apply_redo(commit.ops.clone(), commit.lsn)
                .expect("model apply");
        }
        graph
    }
}

/// The ops of the commit shape `step` at `lsn` (ids derive from the LSN, so
/// no two commits collide and every sequence is applicable).
pub fn ops_for(shape: Shape, lsn: u64) -> Vec<RedoOp> {
    let id = lsn as i64;
    let props =
        |k: &str, v: i64| PropertyMap::share(BTreeMap::from([(k.to_string(), Value::Int(v))]));
    match shape {
        Shape::A => vec![RedoOp::CreateNode {
            id,
            labels: vec!["A".to_string()].into(),
            properties: props("v", id),
        }],
        Shape::B => vec![
            RedoOp::CreateNode {
                id,
                labels: vec!["B".to_string()].into(),
                properties: PropertyMap::share(BTreeMap::new()),
            },
            RedoOp::CreateNode {
                id: id + 1000,
                labels: vec!["B".to_string()].into(),
                properties: PropertyMap::share(BTreeMap::new()),
            },
            RedoOp::CreateRel {
                id,
                start: id,
                end: id + 1000,
                rel_type: "R".to_string(),
                properties: props("w", id),
            },
            RedoOp::SetNodeProp {
                id,
                key: "p".to_string(),
                value: Value::Int(id),
            },
        ],
    }
}

/// A live store on a [`CrashVfs`] plus the model of what was done to it.
pub struct Run {
    pub vfs: Arc<CrashVfs>,
    target: StoreTarget,
    wal: Option<Wal>,
    pub model: Model,
}

impl Run {
    /// Open a fresh store over `inner` (empty). The creating open is part of
    /// the trace.
    pub fn start(inner: Arc<dyn Vfs>, codec: SnapshotCodecKind) -> Self {
        let vfs = CrashVfs::over(inner, true);
        let target = StoreTarget::from_vfs_with_codec(Arc::clone(&vfs) as _, codec)
            .expect("target over CrashVfs");
        let (_graph, wal) = open_store::<Graph>(&target).expect("creating open");
        Self {
            vfs,
            target,
            wal: Some(wal),
            model: Model::default(),
        }
    }

    /// A run over a fresh memory disk.
    pub fn on_memory(codec: SnapshotCodecKind) -> Self {
        Self::start(Arc::new(MemoryVfs::new()), codec)
    }

    fn wal(&mut self) -> &mut Wal {
        self.wal.as_mut().expect("handle is open")
    }

    /// Drive one transition on the real store and record it in the model.
    pub fn apply(&mut self, step: Step) {
        match step {
            Step::AppendA => self.append(Shape::A),
            Step::AppendB => self.append(Shape::B),
            Step::Sync => {
                self.wal().sync().expect("sync");
            }
            Step::Rotate => {
                self.wal().rotate().expect("rotate");
            }
            Step::RotateRelaxed => {
                self.wal().rotate_relaxed().expect("rotate_relaxed");
            }
            Step::Checkpoint => self.checkpoint(),
            Step::Restart => self.restart(),
        }
    }

    fn append(&mut self, shape: Shape) {
        let lsn = self.wal().lsn + 1;
        let ops = ops_for(shape, lsn);
        let begin = self.vfs.trace().len();
        self.vfs.mark(Annotation::new("append_begin", &[lsn]));
        self.wal().append_record(lsn, &ops).expect("append_record");
        self.vfs.mark(Annotation::new("append_end", &[lsn]));
        let trace = self.vfs.trace();
        let writes = trace[begin..]
            .iter()
            .filter_map(|event| match event {
                VfsEvent::Write { path, off, data } => Some((path.clone(), *off, data.clone())),
                _ => None,
            })
            .collect();
        self.model.commits.push(Commit {
            lsn,
            ops,
            writes,
            end_idx: trace.len(),
        });
    }

    fn checkpoint(&mut self) {
        let wal = self.wal();
        wal.rotate().expect("rotate before pin");
        let (pin, _ts) = wal.checkpoint_pin();
        let begin = self.vfs.trace().len();
        self.vfs.mark(Annotation::new("checkpoint_begin", &[pin]));
        let graph = self.model.prefix_graph(pin);
        checkpoint_with_lsn(&self.target, &graph, pin, None).expect("checkpoint dump");
        self.vfs
            .mark(Annotation::new("checkpoint_published", &[pin]));
        let trace = self.vfs.trace();
        let renames: Vec<(String, String)> = trace[begin..]
            .iter()
            .filter_map(|event| match event {
                VfsEvent::Rename { from, to } if to.ends_with("manifest.json") => {
                    Some((from.clone(), to.clone()))
                }
                _ => None,
            })
            .collect();
        for (from, to) in &renames[..renames.len().saturating_sub(1)] {
            let mut anchor_bytes = Vec::new();
            for ev in &trace[begin..] {
                if let VfsEvent::Write { path, off, data } = ev {
                    if path == from {
                        let end = *off as usize + data.len();
                        if anchor_bytes.len() < end {
                            anchor_bytes.resize(end, 0);
                        }
                        anchor_bytes[*off as usize..end].copy_from_slice(data);
                    }
                }
            }
            self.model.manifests.push((to.clone(), anchor_bytes, 0));
        }
        let manifest_path = renames
            .last()
            .map(|(_, to)| to.clone())
            .expect("a checkpoint publishes a manifest by rename");
        let kill = kill_image(&self.vfs);
        let bytes = kill
            .file(&manifest_path)
            .expect("the manifest exists after publication")
            .to_vec();
        if let Some(graph) = kill.file("graph.json") {
            self.model.graph_json.push((graph.to_vec(), pin));
        }
        self.model.manifests.push((manifest_path, bytes, pin));
        self.wal().recycle(pin).expect("recycle");
    }

    fn restart(&mut self) {
        self.wal = None;
        self.model.restarts.push(self.vfs.trace().len());
        let (graph, wal) = open_store::<Graph>(&self.target).expect("live restart");
        let head = wal.lsn;
        assert_eq!(
            state_json(&graph),
            state_json(&self.model.prefix_graph(head)),
            "INV-DUR-2: a live restart changed the state"
        );
        self.wal = Some(wal);
    }
}
