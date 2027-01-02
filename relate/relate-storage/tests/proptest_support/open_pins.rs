//! The kill inside the recovery open (`WalTransition::KilledOpen`), run on a
//! twin of a disk and judged against a clean open of another twin (ADR-1011).
//!
//! # What a killed open must give
//!
//! The open after a kill inside the open must give what a clean open of the
//! same disk gives: the same LSN, the same resident-record digest (no commit
//! lost, none misordered), the same live segment count, and the WAL directory
//! must hold the exact same files (zero shortfall and zero temporary-file
//! litter).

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

/// The open after a kill inside the open must match a clean open's exact LSN,
/// digest, segment count, and directory file listing.
pub fn decide_open(after: &OpenObs, clean: &OpenObs) -> Result<(), String> {
    if after.state.lsn != clean.state.lsn || after.state.op_digest != clean.state.op_digest {
        return Err(format!(
            "the open after a kill inside the open gave LSN {} and digest {:#x}, a clean open gives LSN {} and digest {:#x}: a commit was lost or changed; engine defect, file it with this transition sequence",
            after.state.lsn, after.state.op_digest, clean.state.lsn, clean.state.op_digest
        ));
    }
    if after.state.segments != clean.state.segments {
        return Err(format!(
            "the open after a kill inside the open has segments {:?}, a clean open gives {:?}: engine defect, file it with this transition sequence",
            after.state.segments, clean.state.segments
        ));
    }
    if after.names != clean.names {
        return Err(format!(
            "the open after a kill inside the open lists {:?}, a clean open lists {:?}: engine defect, file it with this transition sequence",
            after.names, clean.names
        ));
    }
    Ok(())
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
    pub verdict: Result<(), String>,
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
        verdict: decide_open(&after_obs, &clean),
        clean,
        after: after_obs,
        twin,
        reopened,
    }
}
