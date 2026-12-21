//! Which defect a finding belongs to, decided from the crash image and trace.
//!
//! A confirmed defect is not fixed in the model change: it is a named entry of
//! [`EXPECTED_FAILURES`], and a finding is accepted only when its image shows
//! that defect's signature. Anything else is a new failure and fails the test.

use relate_storage::SnapshotCodecKind;
use relate_test_support::crash_vfs::{crash_image, CrashImage, Persistence, VfsEvent};

use relate_test_support::crash_vfs::PersistenceBound;

use crate::oracle::{check_image, Ctx, Depth, Finding, Invariant, Kind, Seen};
use crate::sut::{Model, Step};

/// A hypothesis about the WAL and publication protocol (design section 8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Hyp {
    /// An LSN hole across segments: a complete frame survives above a lost one.
    H1,
    /// A new WAL segment's directory entry is never directory-synced.
    H2,
    /// A zero-filled extended tail.
    H3,
    /// The JSON codec replaces `graph.json` before `manifest.json`.
    H4,
    /// A crash inside the creation of the first segment leaves a store that
    /// will not open (found by the model, not in the design).
    H5,
    /// The Parquet parts of a first checkpoint are durable before its
    /// manifest, and the open refuses that shape (found by the model).
    H6,
    /// A relaxed rotation leaves an empty segment that is not the highest;
    /// the open refuses it (found by the model).
    H7,
    /// A reopened WAL treats the segment it adopts as synced, so a rotation
    /// skips its barrier and a frame written before the restart can be lost
    /// beneath later durable frames (found by the model).
    H8,
}

/// One confirmed defect awaiting its tracking record.
pub struct ExpectedFailure {
    pub hypothesis: Hyp,
    /// The tracking record; the placeholder is filled by the maintainer.
    pub ticket: &'static str,
    pub invariant: Invariant,
    pub summary: &'static str,
    /// The shortest sequence whose crash points exhibit it.
    pub minimal: &'static [Step],
    /// The codec the minimal trace runs under.
    pub codec: SnapshotCodecKind,
    /// Whether it needs the strict-POSIX policy (`EntryDurability::DirSyncOnly`).
    pub strict_posix_only: bool,
    /// Whether it needs the opt-in zero-fill crash kind.
    pub zero_fill: bool,
}

/// The one failure message for expected failures that no longer reproduce:
/// names every such entry, then each entry's detail.
pub fn stale_message(stale: &[(&ExpectedFailure, String)]) -> String {
    let names: Vec<String> = stale
        .iter()
        .map(|(entry, _)| format!("{:?} ({})", entry.hypothesis, entry.ticket))
        .collect();
    let details: Vec<String> = stale
        .iter()
        .map(|(entry, detail)| format!("{:?} ({}): {detail}", entry.hypothesis, entry.invariant))
        .collect();
    format!(
        "defect no longer reproduces: remove {} from EXPECTED_FAILURES in {}\n{}",
        names.join(", "),
        file!(),
        details.join("\n")
    )
}

impl ExpectedFailure {
    /// Whether a sweep of sequences up to `n` steps under `bound` must
    /// reproduce this defect: its minimal trace fits, the bound admits the
    /// crash kind it needs, and its codec is compiled.
    pub fn applies(&self, n: usize, bound: &PersistenceBound) -> bool {
        self.minimal.len() <= n && (!self.zero_fill || bound.zero_fill) && self.codec.is_compiled()
    }
}

/// The confirmed defects. The list may only shrink: the driver fails when an
/// entry stops reproducing, and fails on any finding no entry explains.
pub const EXPECTED_FAILURES: [ExpectedFailure; 8] = [
    ExpectedFailure {
        hypothesis: Hyp::H1,
        ticket: "REL8-3879",
        invariant: Invariant::Dur3,
        summary: "a relaxed rotation leaves a hole: the later segment's frames survive without the earlier one's",
        minimal: &[Step::AppendA, Step::RotateRelaxed, Step::AppendA, Step::Sync],
        codec: SnapshotCodecKind::Json,
        strict_posix_only: false,
        zero_fill: false,
    },
    ExpectedFailure {
        hypothesis: Hyp::H2,
        ticket: "REL8-3880",
        invariant: Invariant::Dur1,
        summary: "a WAL segment's directory entry is never synced, so a barriered commit is lost",
        minimal: &[Step::AppendA, Step::Sync],
        codec: SnapshotCodecKind::Json,
        strict_posix_only: true,
        zero_fill: false,
    },
    ExpectedFailure {
        hypothesis: Hyp::H3,
        ticket: "REL8-3881",
        invariant: Invariant::Dur1,
        summary: "a zero-filled unsynced tail of the active segment makes the open fail on a zero payload length",
        minimal: &[Step::AppendA],
        codec: SnapshotCodecKind::Json,
        strict_posix_only: false,
        zero_fill: true,
    },
    ExpectedFailure {
        hypothesis: Hyp::H4,
        ticket: "REL8-3882",
        invariant: Invariant::Dur3,
        summary: "graph.json is durable before manifest.json, so the pair is skewed after a crash",
        minimal: &[Step::AppendA, Step::Checkpoint],
        codec: SnapshotCodecKind::Json,
        strict_posix_only: false,
        zero_fill: false,
    },
    ExpectedFailure {
        hypothesis: Hyp::H5,
        ticket: "REL8-3883",
        invariant: Invariant::Dur1,
        summary: "a crash between creating and writing the first segment leaves a store that fails to open",
        minimal: &[],
        codec: SnapshotCodecKind::Json,
        strict_posix_only: false,
        zero_fill: false,
    },
    ExpectedFailure {
        hypothesis: Hyp::H7,
        ticket: "REL8-3885",
        invariant: Invariant::Dur1,
        summary: "two relaxed rotations can leave an empty segment below the highest, which the open refuses",
        minimal: &[
            Step::AppendA,
            Step::RotateRelaxed,
            Step::AppendA,
            Step::RotateRelaxed,
        ],
        codec: SnapshotCodecKind::Json,
        strict_posix_only: false,
        zero_fill: false,
    },
    ExpectedFailure {
        hypothesis: Hyp::H8,
        ticket: "REL8-3886",
        invariant: Invariant::Dur3,
        summary: "a reopened WAL marks the adopted segment synced, so the next rotation skips its barrier and a hole follows",
        minimal: &[
            Step::AppendA,
            Step::Restart,
            Step::Rotate,
            Step::AppendA,
            Step::Sync,
        ],
        codec: SnapshotCodecKind::Json,
        strict_posix_only: false,
        zero_fill: false,
    },
    ExpectedFailure {
        hypothesis: Hyp::H6,
        ticket: "REL8-3884",
        invariant: Invariant::Dur3,
        summary: "a first checkpoint's parts are durable before its manifest and the open refuses the store",
        minimal: &[Step::AppendA, Step::Checkpoint],
        codec: SnapshotCodecKind::Parquet,
        strict_posix_only: false,
        zero_fill: false,
    },
];

/// The trace with a directory sync of `wal` after every WAL file creation or
/// rename: the protocol as it would run if H2 did not hold.
struct Hardened {
    trace: Vec<VfsEvent>,
    /// `map[i]` is the length of the hardened prefix for an original prefix of `i`.
    map: Vec<usize>,
}

/// The WAL directory of the codecs this suite runs (Parquet and JSON agree).
pub(crate) const WAL_DIR: &str = SnapshotCodecKind::Json.wal_dir();

fn wal_path_str(path: &str) -> bool {
    path.strip_prefix(WAL_DIR)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// The path a directory operation touches under `wal/`: where a create or
/// remove happens, or what a rename produces.
fn wal_path(event: &VfsEvent) -> Option<&str> {
    let path = match event {
        VfsEvent::Create { path } | VfsEvent::Remove { path } => path,
        VfsEvent::Rename { to, .. } => to,
        _ => return None,
    };
    wal_path_str(path).then_some(path.as_str())
}

/// A WAL file creation or rename: the operations the hardening syncs after.
/// A removal is a WAL directory operation but needs no sync of its own.
fn is_wal_entry(event: &VfsEvent) -> bool {
    !matches!(event, VfsEvent::Remove { .. }) && wal_path(event).is_some()
}

/// Whether the directory operation at `index` is already durable in the
/// hardened prefix of length `at`: a later WAL entry operation inside it syncs
/// the whole `wal` directory.
fn synced_by_hardening(trace: &[VfsEvent], index: usize, at: usize) -> bool {
    wal_path(&trace[index]).is_some() && trace[index..at].iter().any(is_wal_entry)
}

fn harden(trace: &[VfsEvent]) -> Hardened {
    let mut out = Vec::with_capacity(trace.len() + 8);
    let mut map = vec![0];
    for event in trace {
        out.push(event.clone());
        if is_wal_entry(event) {
            out.push(VfsEvent::DirSync {
                dir: WAL_DIR.into(),
            });
        }
        map.push(out.len());
    }
    Hardened { trace: out, map }
}

fn hardened_model(model: &Model, map: &[usize]) -> Model {
    let mut model = model.clone();
    for commit in &mut model.commits {
        commit.end_idx = map[commit.end_idx];
    }
    for restart in &mut model.restarts {
        *restart = map[*restart];
    }
    model
}

/// Whether the first frame missing from `img` was written, never barriered,
/// and then followed by a live restart: the open adopted its segment as synced.
fn lost_frame_predates_a_restart(
    model: &Model,
    trace: &[VfsEvent],
    img: &CrashImage,
) -> Option<bool> {
    let c = model.checkpoint_lsn(img).ok()?;
    let Some(frame) = model
        .commits
        .iter()
        .filter(|f| f.lsn > c)
        .find(|f| !f.complete_in(img))
    else {
        return Some(false);
    };
    Some(model.restarts.iter().any(|restart| {
        *restart >= frame.end_idx
            && !trace[frame.end_idx..*restart].iter().any(|event| {
                matches!(event, VfsEvent::FileSync { path } | VfsEvent::Barrier { path } if path == frame.path())
            })
    }))
}

fn wal_segments(img: &CrashImage) -> Vec<(&str, usize)> {
    img.iter()
        .filter(|(path, _)| wal_path_str(path) && path.ends_with(".log"))
        .map(|(path, bytes)| (path, bytes.len()))
        .collect()
}

/// The defect `finding` shows, if one is listed. Under strict POSIX the
/// finding is H2 only when it has H2's shape: an image verdict that
/// reproduces on the recorded trace and is clean once WAL entries are
/// directory-synced. A finding of any other shape (a fixpoint or recycle
/// finding, one that does not reproduce) is never attributed to H2; a failing
/// replay is attributed to what still fails there.
pub fn explain(ctx: &Ctx<'_>, finding: &Finding) -> Option<Hyp> {
    let (model, trace) = (ctx.model, ctx.trace);
    // Two unrelated reasons H2 cannot be the cause: entries already persist
    // under this policy, or the finding came from a crash inside the
    // recovery open (the outer image is healthy).
    let entries_already_persist = crate::oracle::entries_persist(&finding.policy);
    let crashed_inside_open = finding.inner.is_some();
    if entries_already_persist || crashed_inside_open {
        return structural(model, trace, finding);
    }
    if !finding.kinds.iter().all(|kind| kind.is_image_verdict()) {
        return None;
    }
    let mut recheck_seen = Seen::default();
    if check_image(
        ctx,
        finding.at,
        &finding.persistence,
        &finding.policy,
        &mut recheck_seen,
    )
    .is_ok()
    {
        return None;
    }
    let hardened = harden(trace);
    let model2 = hardened_model(model, &hardened.map);
    let at = hardened.map[finding.at];
    let persistence = match &finding.persistence {
        Persistence::Torn { write, at } => Persistence::Torn {
            write: hardened.map[*write],
            at: *at,
        },
        Persistence::DirOrder { keep } => Persistence::DirOrder {
            keep: keep
                .iter()
                .filter(|i| !synced_by_hardening(trace, **i, finding.at))
                .map(|i| hardened.map[*i])
                .collect(),
        },
        other => other.clone(),
    };
    let ctx = Ctx {
        model: &model2,
        trace: &hardened.trace,
        codec: finding.codec,
        depth: Depth::Recovery,
        disk: ctx.disk,
    };
    match check_image(
        &ctx,
        at,
        &persistence,
        &finding.policy,
        &mut Seen::default(),
    ) {
        Ok(()) => Some(Hyp::H2),
        Err(still) => structural(&model2, &hardened.trace, &still),
    }
}

fn structural(model: &Model, trace: &[VfsEvent], finding: &Finding) -> Option<Hyp> {
    let img = finding.inner.clone().unwrap_or_else(|| {
        crash_image(trace, finding.at, &finding.persistence, &finding.policy)
            .expect("crash image of a recorded trace")
    });
    if matches!(finding.persistence, Persistence::ZeroFill { .. }) {
        return Some(Hyp::H3);
    }
    if finding.kinds.contains(&Kind::SuffixHole) {
        return Some(if lost_frame_predates_a_restart(model, trace, &img)? {
            Hyp::H8
        } else {
            Hyp::H1
        });
    }
    let segments = wal_segments(&img);
    if let [(_, len)] = segments[..] {
        if len < relate_storage::MAGIC.len() {
            return Some(Hyp::H5);
        }
    }
    let below_highest = &segments[..segments.len().saturating_sub(1)];
    if below_highest
        .iter()
        .any(|(_, len)| *len < relate_storage::MAGIC.len())
    {
        return Some(Hyp::H7);
    }
    let c = model.checkpoint_lsn(&img).ok()?;
    if let Some(graph) = img.file("graph.json") {
        if model
            .graph_json
            .iter()
            .any(|(bytes, lsn)| bytes.as_slice() == graph && *lsn > c)
        {
            return Some(Hyp::H4);
        }
    }
    let has_manifest = model
        .manifests
        .first()
        .is_some_and(|(path, _, _)| img.file(path).is_some());
    let has_parts = img
        .paths()
        .iter()
        .any(|path| path.starts_with("nodes/") || path.starts_with("relationships/"));
    if !has_manifest && has_parts {
        return Some(Hyp::H6);
    }
    None
}
