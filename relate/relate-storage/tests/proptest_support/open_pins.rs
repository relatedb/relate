//! The kill inside the recovery open (`WalTransition::KilledOpen`), run on a
//! twin of a disk and judged against a clean open of another twin, with the two
//! known engine defects the judgment permits (ADR-1011).
//!
//! # What a killed open must give
//!
//! The open after a kill inside the open must give what a clean open of the
//! same disk gives: the same LSN, the same resident-record digest (no commit
//! lost, none misordered) and the same live segment count, and the WAL
//! directory must hold the same files. Two differences are known engine
//! defects, each pinned narrowly, counted and proven by a control.
//!
//! # Pinned engine defects
//!
//! These are known engine defects; this gate passing is not a clean bill for
//! the open.
//!
//! - **Layout shortfall** (ticket: REL8-4373): a kill after the tail trim and
//!   before the fresh active segment exists leaves one segment where a clean
//!   open gives two. Permitted only when the kill fired inside the open, the
//!   LSN and the digest are equal, and the segment count is short by exactly
//!   one ([`decide_layout`]). The model keeps no segment count after a kill or
//!   a cut (its layout is never known again), so nothing later compares a
//!   count against the missing segment; the follow-on control in
//!   `wal_open_kill/pins.rs` shows the log stays usable (appends, a rotation,
//!   a cut) and any later LSN, digest, lost or misordered record is red.
//! - **Temporary-file litter** (ticket: REL8-4374): a kill while the trimmed
//!   segment is rewritten leaves `<segment>.log.tmp-<hash>` beside it, which
//!   no later open removes. Permitted only after a fired kill inside the open,
//!   only for a name `<segment>.log.tmp-*` whose segment a clean open also
//!   lists, and at most one such file per segment ([`decide_litter`]); any
//!   other name that a clean open does not list is red.
//!
//! The controls named `..._pins_...` go red with "no longer reproduces" when
//! the engine stops showing the defect, so each permission is removed with its
//! fix.

use std::sync::Arc;

use relate_storage::{Vfs, Wal};
use relate_test_support::crash_vfs::{CrashImage, CrashVfs};

use super::wal_model::{canonical_wal_state, CanonicalWalState};
use super::{open_calls, open_under_kill};

/// What an open of a disk left: its canonical state and the names its WAL
/// directory lists, sorted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenObs {
    pub state: CanonicalWalState,
    pub names: Vec<String>,
}

/// Read what `wal` (open over `vfs`) and its directory hold.
pub fn observe(wal: &Wal, vfs: &dyn Vfs, prefix: &str, checkpoint_lsn: u64) -> OpenObs {
    let mut names = vfs.list_dir(prefix).expect("the WAL directory lists");
    names.sort();
    OpenObs {
        state: canonical_wal_state(wal, vfs, prefix, true, checkpoint_lsn),
        names,
    }
}

/// How the segment count of the open after a kill compares with a clean open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutVerdict {
    Same,
    /// One segment short, after a fired kill: the pinned defect.
    PinnedShortfall,
}

/// Whether the open after a kill left files a clean open does not list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LitterVerdict {
    Clean,
    /// The pinned defect: `files` temporary files, one per repaired segment.
    PinnedTmp {
        files: usize,
    },
}

/// Both verdicts of one killed open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenVerdict {
    pub layout: LayoutVerdict,
    pub litter: LitterVerdict,
}

/// The two pinned defects; each owns the "engine fixed" decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenPin {
    Layout,
    Litter,
}

impl OpenPin {
    /// `Err` when a control's sequence no longer drove the defect (`hits` is
    /// the permitted-and-counted occurrences): the engine is fixed, so the
    /// permission goes.
    pub fn still_reproduces(self, hits: usize) -> Result<(), String> {
        if hits > 0 {
            return Ok(());
        }
        let (name, ticket, cue) = match self {
            Self::Layout => (
                "layout shortfall",
                "REL8-4373",
                "decide_layout and the shortfall arm",
            ),
            Self::Litter => ("temporary-file litter", "REL8-4374", "decide_litter"),
        };
        Err(format!(
            "the pinned {name} no longer reproduces: the engine defect is fixed, remove this permission ({ticket}): delete {cue} in open_pins.rs and its control"
        ))
    }
}

/// The open after a kill must keep the LSN and the digest exactly, and may
/// differ in its segment count only by the pinned shortfall.
pub fn decide_layout(
    fired: bool,
    after: &CanonicalWalState,
    clean: &CanonicalWalState,
) -> Result<LayoutVerdict, String> {
    if after.lsn != clean.lsn || after.op_digest != clean.op_digest {
        return Err(format!(
            "the open after a kill inside the open gave LSN {} and digest {:#x}, a clean open gives LSN {} and digest {:#x}: a commit was lost or changed, never covered by a pin (the layout pin REL8-4373 permits a segment shortfall only); engine defect, file it with this transition sequence",
            after.lsn, after.op_digest, clean.lsn, clean.op_digest
        ));
    }
    if after.segments == clean.segments {
        return Ok(LayoutVerdict::Same);
    }
    match (after.segments, clean.segments) {
        (Some(have), Some(want)) if fired && have + 1 == want => Ok(LayoutVerdict::PinnedShortfall),
        _ => Err(format!(
            "the open after a kill inside the open has segments {:?}, a clean open gives {:?} (kill fired: {fired}): only a kill that fired inside the open, with a count short by exactly one, is the pinned layout defect (REL8-4373); engine defect, file it with this transition sequence",
            after.segments, clean.segments
        )),
    }
}

/// The segment a temporary name `<segment>.log.tmp-<rest>` repairs, if it is
/// one.
fn tmp_segment(name: &str) -> Option<String> {
    let (stem, rest) = name.split_once(".log.tmp-")?;
    (!stem.is_empty() && !rest.is_empty()).then(|| format!("{stem}.log"))
}

/// A name the open after a kill lists and a clean open does not must be the
/// pinned litter: a `<segment>.log.tmp-*` file beside a segment a clean open
/// lists, left by a kill that fired inside the open, at most one per segment.
pub fn decide_litter(
    fired: bool,
    after: &[String],
    clean: &[String],
) -> Result<LitterVerdict, String> {
    let extra: Vec<&String> = after.iter().filter(|name| !clean.contains(name)).collect();
    if extra.is_empty() {
        return Ok(LitterVerdict::Clean);
    }
    if !fired {
        return Err(format!(
            "the open lists {extra:?} that a clean open does not, though no kill fired inside it: litter without a kill is never the pinned defect (REL8-4374); engine defect, file it with this transition sequence"
        ));
    }
    let mut repaired: Vec<String> = Vec::new();
    for name in &extra {
        let Some(segment) = tmp_segment(name).filter(|segment| clean.contains(segment)) else {
            return Err(format!(
                "the open after a kill lists {name:?}, which a clean open does not and which is no `<segment>.log.tmp-*` file beside a segment a clean open lists: only that litter is the pinned defect (REL8-4374); engine defect, file it with this transition sequence"
            ));
        };
        if repaired.contains(&segment) {
            return Err(format!(
                "the open after a kill left a second temporary file for {segment}: the pinned litter (REL8-4374) is at most one per repaired segment; engine defect, file it with this transition sequence"
            ));
        }
        repaired.push(segment);
    }
    Ok(LitterVerdict::PinnedTmp {
        files: repaired.len(),
    })
}

/// Both judgments of one killed open.
pub fn decide_open(fired: bool, after: &OpenObs, clean: &OpenObs) -> Result<OpenVerdict, String> {
    Ok(OpenVerdict {
        layout: decide_layout(fired, &after.state, &clean.state)?,
        litter: decide_litter(fired, &after.names, &clean.names)?,
    })
}

/// One kill inside an open, on a twin of a disk, with the open after it.
pub struct KilledOpenRun {
    /// The process died inside the open.
    pub fired: bool,
    /// The mutating calls an unkilled open of the same disk makes.
    pub open_calls: usize,
    /// An unkilled open of the disk changes its directory (it trims a torn
    /// tail and starts a fresh segment): the kill had something to repair.
    pub repairing: bool,
    pub clean: OpenObs,
    pub after: OpenObs,
    pub verdict: Result<OpenVerdict, String>,
    /// The twin the kill ran on, and the WAL its second open returned.
    pub twin: Arc<CrashVfs>,
    pub reopened: Wal,
}

/// Open a twin of `image` with the process killed after `after` mutating
/// calls, open it again, and judge that against a clean open of another twin:
/// the one protocol the state machine and the controls share.
pub fn run_killed_open(
    image: &CrashImage,
    prefix: &str,
    checkpoint_lsn: u64,
    after: usize,
) -> KilledOpenRun {
    let seed = || CrashVfs::over_image(image, true).expect("the image seeds a twin disk");
    let clean_disk = seed();
    let clean_vfs: Arc<dyn Vfs> = Arc::clone(&clean_disk) as _;
    let mut seeded = clean_vfs.list_dir(prefix).expect("the WAL directory lists");
    seeded.sort();
    let clean_wal = Wal::open(Arc::clone(&clean_vfs), prefix, checkpoint_lsn)
        .expect("a clean open of the twin disk");
    let clean = observe(&clean_wal, &*clean_vfs, prefix, checkpoint_lsn);
    let open_calls = open_calls(&seed, prefix, checkpoint_lsn);

    let twin = seed();
    let (_attempt, fired) = open_under_kill(&twin, prefix, checkpoint_lsn, after);
    let twin_vfs: Arc<dyn Vfs> = Arc::clone(&twin) as _;
    let reopened = Wal::open(Arc::clone(&twin_vfs), prefix, checkpoint_lsn)
        .expect("the open after a kill inside the open");
    let after_obs = observe(&reopened, &*twin_vfs, prefix, checkpoint_lsn);
    KilledOpenRun {
        fired,
        open_calls,
        repairing: seeded != clean.names,
        verdict: decide_open(fired, &after_obs, &clean),
        clean,
        after: after_obs,
        twin,
        reopened,
    }
}
