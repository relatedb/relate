//! Controls for the killed-open judgment (`decide_open`) and follow-on
//! usability: every killed open on a torn-append disk must match a clean open's
//! exact LSN, digest, segment count, and directory listing with zero shortfall
//! and zero temporary-file litter, and the log left by a killed open stays
//! usable across appends, a rotation, and a subsequent power cut.

use std::sync::Arc;

use relate_storage::{Vfs, Wal};
use relate_test_support::crash_vfs::{
    crash_image, CrashImage, CrashPolicy, CrashVfs, EntryDurability, Persistence,
};

use super::super::proptest_support::open_pins::{
    decide_open, run_killed_open, KilledOpenRun, OpenObs,
};
use super::super::proptest_support::wal_model::{CanonicalWalState, OPEN_CALLS};
use super::{disk, node};

const POLICY: CrashPolicy = CrashPolicy::pessimistic(EntryDurability::FileSyncPersists);

/// The disk a kill inside the second append of a log holding one commit
/// leaves, as a restart finds it (the kill image of the trace).
fn torn_append_image() -> CrashImage {
    let (crash, fired) = disk(Some(("append", 1)), false);
    assert!(fired, "the kill inside the append fires");
    let trace = crash.trace();
    crash_image(&trace, trace.len(), &Persistence::Kill, &POLICY).expect("kill image")
}

/// A killed open at every budget `0..OPEN_CALLS` of the torn-append disk must
/// match a clean open's exact LSN, digest, segment count, and directory listing.
#[test]
fn a_killed_open_matches_a_clean_open_at_every_budget() {
    let image = torn_append_image();
    let mut fired_any = false;
    for after in 0..OPEN_CALLS {
        let run = run_killed_open(&image, "wal", 0, after);
        assert_eq!(
            run.fired,
            after < run.open_calls,
            "a budget below the open's {} calls kills it, one above spares it: n = {after}",
            run.open_calls
        );
        if let Err(failure) = &run.verdict {
            panic!("a kill after {after} calls: {failure}");
        }
        assert_eq!(run.after.state, run.clean.state, "n = {after}");
        assert_eq!(run.after.names, run.clean.names, "n = {after}");
        fired_any |= run.fired;
    }
    assert!(fired_any, "at least one budget must fire inside the open");
}

fn obs(lsn: u64, op_digest: u64, segments: usize, names: &[&str]) -> OpenObs {
    OpenObs {
        state: CanonicalWalState {
            lsn,
            op_digest,
            segments: Some(segments),
        },
        names: names.iter().map(|name| (*name).to_string()).collect(),
    }
}

#[test]
fn decide_open_rejects_any_divergence() {
    let clean = obs(3, 9, 2, &["00000001.log", "00000002.log"]);
    assert_eq!(decide_open(&clean, &clean), Ok(()));
    assert!(decide_open(&obs(2, 9, 2, &["00000001.log", "00000002.log"]), &clean).is_err());
    assert!(decide_open(&obs(3, 8, 2, &["00000001.log", "00000002.log"]), &clean).is_err());
    assert!(decide_open(&obs(3, 9, 1, &["00000001.log", "00000002.log"]), &clean).is_err());
    assert!(decide_open(
        &obs(
            3,
            9,
            2,
            &["00000001.log", "00000001.log.tmp-ab12", "00000002.log"]
        ),
        &clean
    )
    .is_err());
}

/// The follow-on: the LSNs a trace replays, live and on the power-cut image,
/// must be exactly `want`. `Err` names the difference.
fn check_follow_on(live: &[u64], cut: &[u64], want: &[u64]) -> Result<(), String> {
    for (what, got) in [("live", live), ("after a power cut", cut)] {
        if got != want {
            return Err(format!(
                "after a killed open the log replays {got:?} {what}, not {want:?}: a record was lost or misordered; engine defect, file it with this transition sequence"
            ));
        }
    }
    Ok(())
}

fn lsns(wal: &Wal) -> Vec<u64> {
    wal.replay(0)
        .expect("the WAL replays")
        .iter()
        .map(|record| record.lsn)
        .collect()
}

/// On the twin a killed open left: append, sync, rotate, append, sync, then
/// replay live and on the power-cut image of the twin's trace. `lose` skips the
/// second commit, planting a lost record the check must reject.
fn follow_on(run: &mut KilledOpenRun, lose: bool) -> Result<(), String> {
    let wal = &mut run.reopened;
    if !lose {
        wal.append_commit(2, &node(2)).expect("append");
        wal.sync().expect("sync");
    }
    wal.rotate().expect("rotate");
    wal.append_commit(3, &node(3)).expect("append");
    wal.sync().expect("sync");
    let live = lsns(wal);
    let trace = run.twin.trace();
    let image = crash_image(&trace, trace.len(), &Persistence::PowerLoss, &POLICY)
        .expect("power-cut image");
    let cut_disk = CrashVfs::over_image(&image, true).expect("seed the cut disk");
    let cut =
        Wal::open(Arc::clone(&cut_disk) as Arc<dyn Vfs>, "wal", 0).expect("open after the cut");
    check_follow_on(&live, &lsns(&cut), &[1, 2, 3])
}

/// After every fired killed open on the torn-append disk, the log takes an
/// append, a rotation and another append, and replays 1, 2, 3 live and after a
/// power cut: nothing is lost or misordered.
#[test]
fn a_log_left_by_a_killed_open_stays_usable() {
    let image = torn_append_image();
    let mut fired_count = 0usize;
    for after in 0..OPEN_CALLS {
        let mut run = run_killed_open(&image, "wal", 0, after);
        if let Err(failure) = &run.verdict {
            panic!("a kill after {after} calls: {failure}");
        }
        if run.fired {
            fired_count += 1;
            follow_on(&mut run, false).unwrap_or_else(|failure| panic!("n = {after}: {failure}"));
        }
    }
    assert!(fired_count > 0, "at least one killed open must fire");
}

/// A lost or misordered record fails the follow-on check, on crafted input and
/// on the real engine with a commit left out.
#[test]
fn the_follow_on_check_rejects_a_lost_or_misordered_record() {
    assert_eq!(check_follow_on(&[1, 2, 3], &[1, 2, 3], &[1, 2, 3]), Ok(()));
    for (live, cut) in [
        (&[1, 3][..], &[1, 2, 3][..]),
        (&[1, 2, 3], &[1, 3]),
        (&[1, 3, 2], &[1, 2, 3]),
        (&[1, 2, 3], &[1, 2, 3, 3]),
    ] {
        assert!(check_follow_on(live, cut, &[1, 2, 3]).is_err());
    }
    let image = torn_append_image();
    let mut again = (0..OPEN_CALLS)
        .map(|after| run_killed_open(&image, "wal", 0, after))
        .find(|run| run.fired)
        .expect("a fired killed open");
    let failure = follow_on(&mut again, true).expect_err("a lost commit is caught");
    assert!(failure.contains("lost or misordered"), "{failure}");
}
