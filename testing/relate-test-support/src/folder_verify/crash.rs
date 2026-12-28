use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

use relate_engine_api::RedoOp;
use relate_executor::Graph;
use relate_storage::{checkpoint_with_lsn, open_store, StoreTarget, Wal};

use crate::crash_vfs::{
    crash_image, crash_points, out_of_order_choices, persistence_choices, Annotation, CrashImage,
    CrashPolicy, CrashState, CrashVfs, DirOrderBound, EntryDurability, Persistence,
    PersistenceBound, VfsEvent,
};
use crate::graph::signature;

use super::{
    commit_touch, is_wal_segment, open_target, FolderWorkload, JOURNAL_INTENT, SIDECAR_MANIFEST,
};

const KILL_POLICY: CrashPolicy = CrashPolicy::pessimistic(EntryDurability::FileSyncPersists);

const POLICIES: [CrashPolicy; 2] = [
    KILL_POLICY,
    CrashPolicy::pessimistic(EntryDurability::DirSyncOnly),
];

const MAX_KILL_BUDGET: usize = 1024;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum CheckDepth {
    Recovery,
    Fixpoint,
}

#[derive(Clone, Copy)]
enum FinalStep {
    Checkpoint,
    LeaveInWal,
}

#[derive(PartialEq, Eq, Hash)]
struct ImageBytes(Vec<(String, Vec<u8>)>);

impl ImageBytes {
    fn of(img: &CrashImage) -> Self {
        Self(
            img.iter()
                .map(|(p, b)| (p.to_owned(), b.to_vec()))
                .collect(),
        )
    }
}

#[derive(PartialEq, Eq, Hash)]
struct SeenKey {
    image: ImageBytes,
    c: u64,
    k: u64,
    rolled_lsn: Option<u64>,
    depth: CheckDepth,
    policy: CrashPolicy,
}

struct RecordedCommit {
    lsn: u64,
    segment: String,
    writes: Vec<(u64, Vec<u8>)>,
    end_idx: usize,
}

impl RecordedCommit {
    fn from_trace(lsn: u64, events: &[VfsEvent], end_idx: usize) -> Self {
        let mut segment: Option<String> = None;
        let mut writes = Vec::new();
        for event in events {
            if let VfsEvent::Write { path, off, data } = event {
                match &segment {
                    None => segment = Some(path.clone()),
                    Some(existing) => assert_eq!(
                        existing, path,
                        "commit {lsn} wrote across multiple WAL segments: {existing} and {path}"
                    ),
                }
                writes.push((*off, data.clone()));
            }
        }
        let segment = segment.unwrap_or_else(|| panic!("commit {lsn} wrote no WAL bytes"));
        Self {
            lsn,
            segment,
            writes,
            end_idx,
        }
    }

    fn complete_in(&self, img: &CrashImage) -> bool {
        let Some(bytes) = img.file(&self.segment) else {
            return false;
        };
        self.writes.iter().all(|(off, data)| {
            usize::try_from(*off)
                .ok()
                .and_then(|start| start.checked_add(data.len()).map(|end| (start, end)))
                .is_some_and(|(start, end)| bytes.get(start..end) == Some(data.as_slice()))
        })
    }
}

struct Ack {
    at: usize,
    lsns: Vec<u64>,
}

struct FolderCrashModel {
    expected_states: BTreeMap<u64, String>,
    commits: Vec<RecordedCommit>,
    attempted_checkpoints: BTreeSet<u64>,
    acks: Vec<Ack>,
}

struct RecoveredPrefix {
    c: u64,
    k: u64,
    above: Vec<u64>,
}

impl FolderCrashModel {
    fn new(initial_state: String) -> Self {
        Self {
            expected_states: BTreeMap::from([(0, initial_state)]),
            commits: Vec::new(),
            attempted_checkpoints: BTreeSet::new(),
            acks: Vec::new(),
        }
    }

    fn acknowledge(&mut self, trace: &[VfsEvent]) {
        let lsns = self
            .commits
            .iter()
            .filter(|commit| {
                commit.end_idx <= trace.len()
                    && trace[commit.end_idx..].iter().any(|event| {
                        matches!(
                            event,
                            VfsEvent::FileSync { path } | VfsEvent::Barrier { path }
                            if path == &commit.segment
                        )
                    })
            })
            .map(|commit| commit.lsn)
            .collect();
        self.acks.push(Ack {
            at: trace.len(),
            lsns,
        });
    }

    fn barriered_lsn(&self, at: usize) -> u64 {
        self.acks
            .iter()
            .filter(|ack| ack.at <= at)
            .flat_map(|ack| ack.lsns.iter().copied())
            .max()
            .unwrap_or(0)
    }

    fn checkpoint_lsn(&self, img: &CrashImage) -> Result<u64, String> {
        let Some(bytes) = img.file(SIDECAR_MANIFEST) else {
            return Ok(0);
        };
        let lsn =
            manifest_lsn(bytes).map_err(|e| format!("{SIDECAR_MANIFEST} is unreadable: {e}"))?;
        if lsn == 0 || self.attempted_checkpoints.contains(&lsn) {
            Ok(lsn)
        } else {
            Err(format!(
                "{SIDECAR_MANIFEST} names checkpoint LSN {lsn}, which no checkpoint attempted"
            ))
        }
    }

    fn contiguous_from(&self, base: u64, img: &CrashImage) -> u64 {
        let mut k = base;
        while self
            .commits
            .iter()
            .find(|c| c.lsn == k + 1)
            .is_some_and(|c| c.complete_in(img))
        {
            k += 1;
        }
        k
    }

    fn recovered_prefix(&self, img: &CrashImage) -> Result<RecoveredPrefix, String> {
        let c = self.checkpoint_lsn(img)?;
        let k = self.contiguous_from(c, img);
        let above = self
            .commits
            .iter()
            .filter(|c| c.lsn > k && c.complete_in(img))
            .map(|c| c.lsn)
            .collect();
        Ok(RecoveredPrefix { c, k, above })
    }

    fn roll_forward_lsn(&self, img: &CrashImage) -> Result<Option<u64>, String> {
        let Some(bytes) = img.file(JOURNAL_INTENT) else {
            return Ok(None);
        };
        let lsn =
            manifest_lsn(bytes).map_err(|e| format!("{JOURNAL_INTENT} is unreadable: {e}"))?;
        if self.attempted_checkpoints.contains(&lsn) {
            Ok(Some(lsn))
        } else {
            Err(format!(
                "journal intent names checkpoint LSN {lsn}, which no checkpoint attempted"
            ))
        }
    }

    fn state_at(&self, lsn: u64) -> &str {
        self.expected_states
            .get(&lsn)
            .map(String::as_str)
            .unwrap_or_else(|| panic!("no recorded expected state for LSN {lsn}"))
    }
}

fn manifest_lsn(bytes: &[u8]) -> Result<u64, String> {
    let doc: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|e| format!("invalid manifest JSON: {e}"))?;
    doc.get("checkpoint_lsn")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| "manifest JSON missing u64 'checkpoint_lsn'".to_string())
}

fn kill_image(vfs: &CrashVfs) -> CrashImage {
    let trace = vfs.trace();
    crash_image(&trace, trace.len(), &Persistence::Kill, &KILL_POLICY).expect("kill image")
}

fn open_crash_image(
    img: &CrashImage,
    workload: &dyn FolderWorkload,
) -> Result<(Graph, Arc<CrashVfs>), String> {
    let vfs = CrashVfs::over_image(img, true).map_err(|e| e.to_string())?;
    let target = open_target(Arc::clone(&vfs) as _, workload);
    let (graph, wal) = open_store::<Graph>(&target).map_err(|e| e.to_string())?;
    drop(wal);
    Ok((graph, vfs))
}

fn seed_image(workload: &dyn FolderWorkload) -> CrashImage {
    CrashImage::new(workload.seed_files())
}

fn record_commit(
    vfs: &CrashVfs,
    target: &StoreTarget,
    graph: &Graph,
    wal: &mut Wal,
    model: &mut FolderCrashModel,
    ops: Vec<RedoOp>,
) {
    let touch = commit_touch(target, graph, &ops);

    let commit_ts = graph.commit_ts() + 1;
    let lsn = wal.lsn + 1;
    let begin = vfs.trace().len();
    vfs.mark(Annotation::new("append_begin", &[lsn]));
    wal.append_record(commit_ts, &ops).expect("wal append");
    vfs.mark(Annotation::new("append_end", &[lsn]));

    let trace = vfs.trace();
    model.commits.push(RecordedCommit::from_trace(
        lsn,
        &trace[begin..],
        trace.len(),
    ));

    graph.apply_redo(ops, commit_ts).expect("apply_redo");
    if let Some(touch) = touch {
        target
            .folder()
            .expect("folder open")
            .record(&touch, commit_ts);
    }
    model.expected_states.insert(lsn, signature(graph));

    wal.sync().expect("wal sync");
    model.acknowledge(&vfs.trace());
}

fn record_checkpoint(
    vfs: &CrashVfs,
    target: &StoreTarget,
    graph: &Graph,
    wal: &mut Wal,
    model: &mut FolderCrashModel,
) {
    wal.rotate().expect("wal rotate");
    model.acknowledge(&vfs.trace());
    let (pin, _) = wal.checkpoint_pin();
    model.attempted_checkpoints.insert(pin);
    vfs.mark(Annotation::new("checkpoint_begin", &[pin]));
    checkpoint_with_lsn(target, graph, pin, None).expect("checkpoint");
    vfs.mark(Annotation::new("checkpoint_published", &[pin]));
    wal.recycle(pin).expect("wal recycle");
    model.acknowledge(&vfs.trace());
}

fn record_prefix(
    vfs: &CrashVfs,
    target: &StoreTarget,
    graph: &Graph,
    wal: &mut Wal,
    model: &mut FolderCrashModel,
    workload: &dyn FolderWorkload,
    final_step: FinalStep,
) {
    let steps = workload.mutation_count();
    for step in 0..steps {
        let ops = workload.mutation_ops(step, graph);
        assert!(!ops.is_empty(), "mutation step {step} produced empty ops");
        record_commit(vfs, target, graph, wal, model, ops);
        let is_last = step + 1 == steps;
        if !is_last || matches!(final_step, FinalStep::Checkpoint) {
            record_checkpoint(vfs, target, graph, wal, model);
        }
    }
}

fn verify_recycle_after_publication(
    model: &FolderCrashModel,
    trace: &[VfsEvent],
    seed_end: usize,
    policy: &CrashPolicy,
) {
    let mut saw_wal_removal = 0usize;
    for (index, event) in trace.iter().enumerate().skip(seed_end) {
        let VfsEvent::Remove { path } = event else {
            continue;
        };
        if !is_wal_segment(path) {
            continue;
        }
        saw_wal_removal += 1;
        let max_lsn = model
            .commits
            .iter()
            .filter(|c| &c.segment == path)
            .map(|c| c.lsn)
            .max()
            .unwrap_or(0);
        let durable =
            crash_image(trace, index, &Persistence::PowerLoss, policy).expect("durable image");
        let c = model
            .checkpoint_lsn(&durable)
            .unwrap_or_else(|err| panic!("recycle check at event {index} ({policy:?}): {err}"));
        assert!(
            c >= max_lsn,
            "INV-DUR-3(1): WAL segment {path} (commits up to {max_lsn}) removed at event {index} \
             with durable manifest at {c} ({policy:?})"
        );
    }
    assert!(
        saw_wal_removal > 0,
        "INV-DUR-3(1): expected at least one WAL segment removal after checkpoint ({policy:?})"
    );
}

#[derive(Clone, Copy)]
struct CheckCtx<'a> {
    model: &'a FolderCrashModel,
    trace: &'a [VfsEvent],
    workload: &'a dyn FolderWorkload,
    policy: CrashPolicy,
    depth: CheckDepth,
}

fn verify_fixpoint(
    ctx: &CheckCtx<'_>,
    img: &CrashImage,
    open_vfs: &CrashVfs,
    expected: &str,
    context: &str,
) {
    let s1 = kill_image(open_vfs);
    let (graph2, vfs2) = open_crash_image(&s1, ctx.workload)
        .unwrap_or_else(|e| panic!("{context}: second open failed: {e}"));
    assert_eq!(
        signature(&graph2),
        expected,
        "{context}: second open changed recovered state"
    );
    let s2 = kill_image(&vfs2);
    assert!(
        s2.iter().eq(s1.iter()),
        "{context}: second open changed store bytes"
    );

    let seeded = CrashVfs::over_image(img, true)
        .expect("seed inner trace")
        .trace()
        .len();
    let open_trace = open_vfs.trace();
    let bound = PersistenceBound::default();
    let mut inner_seen: HashSet<ImageBytes> = HashSet::new();
    for inner_at in crash_points(&open_trace).filter(|at| *at > seeded) {
        let choices =
            persistence_choices(&open_trace, inner_at, &bound, &ctx.policy).expect("inner choices");
        for inner_p in choices {
            let inner =
                crash_image(&open_trace, inner_at, &inner_p, &ctx.policy).expect("inner image");
            if !inner_seen.insert(ImageBytes::of(&inner)) {
                continue;
            }
            let (inner_graph, _) = open_crash_image(&inner, ctx.workload).unwrap_or_else(|e| {
                panic!(
                    "{context}: crash inside recovery open at event {inner_at} ({inner_p:?}) failed: {e}"
                )
            });
            assert_eq!(
                signature(&inner_graph),
                expected,
                "{context}: crash inside recovery open at event {inner_at} ({inner_p:?}) \
                 recovered a different state"
            );
        }
    }
}

fn check_one_image(
    ctx: &CheckCtx<'_>,
    at: usize,
    persistence: &Persistence,
    seen: &mut HashSet<SeenKey>,
) {
    let CheckCtx {
        model,
        trace,
        workload,
        policy,
        depth,
    } = *ctx;
    let img = crash_image(trace, at, persistence, &policy).expect("crash image");
    let context = format!("crash at event {at} ({persistence:?}, {policy:?})");
    let RecoveredPrefix { c, k, above } = model
        .recovered_prefix(&img)
        .unwrap_or_else(|e| panic!("{context}: {e}"));
    assert!(
        above.is_empty(),
        "{context}: INV-DUR-3(3) suffix hole — frames {above:?} survive above {k}"
    );
    let barriered = model.barriered_lsn(at);
    assert!(
        barriered <= k,
        "{context}: INV-DUR-1 barriered commit {barriered} lost (image recovers to {k})"
    );
    let rolled_lsn = model
        .roll_forward_lsn(&img)
        .unwrap_or_else(|e| panic!("{context}: {e}"))
        .filter(|lsn| *lsn >= k)
        .map(|lsn| model.contiguous_from(lsn, &img));

    let dedup_key = SeenKey {
        image: ImageBytes::of(&img),
        c,
        k,
        rolled_lsn,
        depth,
        policy,
    };
    if !seen.insert(dedup_key) {
        return;
    }

    let (graph, open_vfs) = open_crash_image(&img, workload)
        .unwrap_or_else(|e| panic!("{context}: INV-DUR-1 recovery open failed: {e}"));
    let got = signature(&graph);
    let mut legal_lsns = BTreeSet::from([k]);
    if let Some(rolled) = rolled_lsn {
        legal_lsns.insert(rolled);
    }
    let expected = match legal_lsns
        .iter()
        .copied()
        .find(|&lsn| got == model.state_at(lsn))
    {
        Some(lsn) => model.state_at(lsn),
        None => {
            let expected_list: Vec<String> = legal_lsns
                .iter()
                .map(|&lsn| format!("LSN {lsn}: {}", model.state_at(lsn)))
                .collect();
            panic!(
                "{context}: INV-DUR-1 recovered state diverged from legal LSNs {legal_lsns:?}\n\
                 got: {got}\n\
                 expected one of:\n{}",
                expected_list.join("\n")
            );
        }
    };

    if depth == CheckDepth::Fixpoint {
        verify_fixpoint(ctx, &img, &open_vfs, expected, &context);
    }
}

fn verify_killed_checkpoint(workload: &dyn FolderWorkload) {
    let seed = seed_image(workload);
    let setup_vfs = CrashVfs::over_image(&seed, true).expect("seed killed-checkpoint vfs");
    let setup_target = open_target(Arc::clone(&setup_vfs) as _, workload);
    let (graph, mut wal) = open_store::<Graph>(&setup_target).expect("killed-checkpoint open");
    let mut model = FolderCrashModel::new(signature(&graph));

    record_prefix(
        &setup_vfs,
        &setup_target,
        &graph,
        &mut wal,
        &mut model,
        workload,
        FinalStep::LeaveInWal,
    );

    let expected_lsn = wal.lsn;
    let expected_state = signature(&graph);
    let pre_cp_img = kill_image(&setup_vfs);
    drop(wal);
    drop(graph);
    drop(setup_target);

    let mut exercised = 0usize;
    for after in 0..MAX_KILL_BUDGET {
        let vfs = CrashVfs::over_image(&pre_cp_img, true).expect("seed kill iteration");
        let target = open_target(Arc::clone(&vfs) as _, workload);
        let (graph, mut wal) = open_store::<Graph>(&target).expect("open before kill");
        wal.rotate().expect("rotate before armed kill");
        let (pin, _) = wal.checkpoint_pin();

        vfs.arm_crash_after(after);
        let outcome = checkpoint_with_lsn(&target, &graph, pin, None);
        let killed = vfs.state() == CrashState::Dead;
        vfs.revive();
        drop(wal);
        drop(graph);
        drop(target);

        if !killed {
            outcome.unwrap_or_else(|e| {
                panic!("killed-checkpoint iteration after={after} failed without kill: {e}")
            });
            break;
        }
        assert!(
            outcome.is_err(),
            "killed-checkpoint after={after} died without returning an error"
        );
        exercised += 1;

        let fresh_target = open_target(Arc::clone(&vfs) as _, workload);
        let (recovered, mut recovered_wal) =
            open_store::<Graph>(&fresh_target).unwrap_or_else(|e| {
                panic!(
                    "fresh FolderOpen recovery after killed checkpoint (after={after}) failed: {e}"
                )
            });
        assert_eq!(
            recovered_wal.lsn, expected_lsn,
            "killed checkpoint (after={after}) recovered wrong LSN"
        );
        assert_eq!(
            signature(&recovered),
            expected_state,
            "killed checkpoint (after={after}) recovered wrong graph state"
        );

        recovered_wal
            .rotate()
            .expect("rotate after killed-checkpoint recovery");
        let (pin2, _) = recovered_wal.checkpoint_pin();
        checkpoint_with_lsn(&fresh_target, &recovered, pin2, None).unwrap_or_else(|e| {
            panic!("follow-up checkpoint after killed checkpoint (after={after}) failed: {e}")
        });
        recovered_wal.recycle(pin2).expect("recycle follow-up");
        drop(recovered_wal);
        drop(recovered);
        drop(fresh_target);

        let verify_target = open_target(Arc::clone(&vfs) as _, workload);
        let (reloaded, _) = open_store::<Graph>(&verify_target).unwrap_or_else(|e| {
            panic!("reopen after follow-up checkpoint (after={after}) failed: {e}")
        });
        assert_eq!(
            signature(&reloaded),
            expected_state,
            "follow-up checkpoint reload after killed checkpoint (after={after}) drifted"
        );
    }

    assert!(
        exercised > 0,
        "killed-checkpoint sweep must exercise at least one kill point inside checkpoint"
    );
}

/// Verifies folder-codec crash recovery under CrashVfs: Recovery, Fixpoint, OutOfOrder/ZeroFill, and killed-checkpoint recovery with a fresh `FolderOpen`.
pub fn assert_folder_crash_recovery(workload: &dyn FolderWorkload) {
    assert!(
        workload.mutation_count() >= 1,
        "FolderWorkload::mutation_count must be at least 1"
    );

    let seed = seed_image(workload);
    let vfs = CrashVfs::over_image(&seed, true).expect("seed crash vfs");
    let seed_end = vfs.trace().len();

    let target = open_target(Arc::clone(&vfs) as _, workload);
    let (graph, mut wal) = open_store::<Graph>(&target).expect("creating open on CrashVfs");
    let mut model = FolderCrashModel::new(signature(&graph));

    record_prefix(
        &vfs,
        &target,
        &graph,
        &mut wal,
        &mut model,
        workload,
        FinalStep::Checkpoint,
    );

    let trace = vfs.trace();
    let points: Vec<usize> = crash_points(&trace).filter(|at| *at >= seed_end).collect();
    let default_bound = PersistenceBound::default();
    let zero_fill_bound = PersistenceBound {
        torn: false,
        dir_order: DirOrderBound::RenamesOnly,
        zero_fill: true,
    };

    let mut seen: HashSet<SeenKey> = HashSet::new();
    for policy in POLICIES {
        verify_recycle_after_publication(&model, &trace, seed_end, &policy);
        for &at in &points {
            let cases = persistence_choices(&trace, at, &default_bound, &policy)
                .expect("choices")
                .into_iter()
                .map(|p| (p, CheckDepth::Fixpoint))
                .chain(
                    persistence_choices(&trace, at, &zero_fill_bound, &policy)
                        .expect("zero_fill choices")
                        .into_iter()
                        .filter(|p| matches!(p, Persistence::ZeroFill { .. }))
                        .chain(
                            out_of_order_choices(&trace, at, &policy)
                                .expect("out_of_order choices"),
                        )
                        .map(|p| (p, CheckDepth::Recovery)),
                );
            for (persistence, depth) in cases {
                let ctx = CheckCtx {
                    model: &model,
                    trace: &trace,
                    workload,
                    policy,
                    depth,
                };
                check_one_image(&ctx, at, &persistence, &mut seen);
            }
        }
    }

    verify_killed_checkpoint(workload);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_lsn_validates_manifest_against_attempted_checkpoints() {
        let mut model = FolderCrashModel::new("init".to_string());
        model.attempted_checkpoints.insert(3);

        assert_eq!(model.checkpoint_lsn(&CrashImage::new(vec![])), Ok(0));
        assert_eq!(
            model.checkpoint_lsn(&CrashImage::new(vec![(
                SIDECAR_MANIFEST.to_string(),
                br#"{"checkpoint_lsn":0}"#.to_vec(),
            )])),
            Ok(0)
        );
        assert_eq!(
            model.checkpoint_lsn(&CrashImage::new(vec![(
                SIDECAR_MANIFEST.to_string(),
                br#"{"checkpoint_lsn":3}"#.to_vec(),
            )])),
            Ok(3)
        );
        assert!(model
            .checkpoint_lsn(&CrashImage::new(vec![(
                SIDECAR_MANIFEST.to_string(),
                br#"{"checkpoint_lsn":9}"#.to_vec(),
            )]))
            .is_err());
        assert!(model
            .checkpoint_lsn(&CrashImage::new(vec![(
                SIDECAR_MANIFEST.to_string(),
                b"{corrupt".to_vec(),
            )]))
            .is_err());
    }
}
