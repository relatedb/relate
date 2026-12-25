//! The controls of the two pinned open defects (layout shortfall: ticket
//! REL8-4373; temporary-file litter: ticket REL8-4374): each permission is
//! narrow, each goes red the moment the engine stops showing its defect, and a
//! log left short of a segment stays usable: the follow-on control must stay
//! green, and any later divergence is red, never covered by a pin.

use std::sync::Arc;

use relate_storage::{Vfs, Wal};
use relate_test_support::crash_vfs::{
    crash_image, CrashImage, CrashPolicy, CrashVfs, EntryDurability, Persistence,
};

use super::super::proptest_support::open_pins::{
    decide_layout, decide_litter, run_killed_open, KilledOpenRun, LayoutVerdict, LitterVerdict,
    OpenPin,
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

fn require_pinned(pin: OpenPin, hits: usize) {
    if let Err(fixed) = pin.still_reproduces(hits) {
        panic!("{fixed}");
    }
}

/// A killed open at each budget of the torn-append disk, measured: the budgets
/// at which each pin is permitted, from the real engine and not a literal.
struct Scan {
    shortfall: Vec<usize>,
    litter: Vec<usize>,
    runs: Vec<(usize, KilledOpenRun)>,
}

fn scan() -> Scan {
    let image = torn_append_image();
    let mut found = Scan {
        shortfall: Vec::new(),
        litter: Vec::new(),
        runs: Vec::new(),
    };
    for after in 0..OPEN_CALLS {
        let run = run_killed_open(&image, "wal", 0, after);
        let verdict = run
            .verdict
            .as_ref()
            .unwrap_or_else(|failure| panic!("a kill after {after} calls: {failure}"));
        if verdict.layout == LayoutVerdict::PinnedShortfall {
            found.shortfall.push(after);
        }
        if matches!(verdict.litter, LitterVerdict::PinnedTmp { .. }) {
            found.litter.push(after);
        }
        found.runs.push((after, run));
    }
    eprintln!(
        "killed open of a torn append: layout shortfall at n = {:?}, litter at n = {:?}",
        found.shortfall, found.litter
    );
    found
}

/// The pinned layout defect: a kill after the tail trim and before the fresh
/// segment exists leaves one segment where a clean open gives two. Red with
/// "no longer reproduces" once the engine finishes the repair: remove the
/// shortfall arm in `open_pins.rs` and this test.
#[test]
fn a_killed_open_pins_the_layout_shortfall_defect() {
    let found = scan();
    require_pinned(OpenPin::Layout, found.shortfall.len());
    for (after, run) in &found.runs {
        assert_eq!(
            run.fired,
            *after < run.open_calls,
            "a budget below the open's {} calls kills it, one above spares it: n = {after}",
            run.open_calls
        );
        assert_eq!(run.after.state.lsn, run.clean.state.lsn);
        assert_eq!(run.after.state.op_digest, run.clean.state.op_digest);
        if found.shortfall.contains(after) {
            assert_eq!(
                run.after.state.segments.map(|n| n + 1),
                run.clean.state.segments,
                "a pinned shortfall is exactly one segment: n = {after}"
            );
        }
    }
}

/// The pinned litter defect: a kill while the trimmed segment is rewritten
/// leaves a temporary file no later open removes. Red with "no longer
/// reproduces" once the engine cleans it: remove the litter arm in
/// `open_pins.rs` and this test.
#[test]
fn a_killed_open_pins_the_temporary_file_litter_defect() {
    let found = scan();
    require_pinned(OpenPin::Litter, found.litter.len());
    for after in &found.litter {
        let (_, run) = &found.runs[*after];
        let stray: Vec<&String> = run
            .after
            .names
            .iter()
            .filter(|name| !run.clean.names.contains(name))
            .collect();
        assert!(
            stray.iter().all(|name| name.contains(".log.tmp-")),
            "n = {after}: {stray:?}"
        );
    }
}

#[test]
fn a_fixed_engine_turns_each_open_pin_red_with_the_removal_cue() {
    for (pin, ticket) in [
        (OpenPin::Layout, "REL8-4373"),
        (OpenPin::Litter, "REL8-4374"),
    ] {
        let message = pin.still_reproduces(0).unwrap_err();
        let cue = format!(
            "no longer reproduces: the engine defect is fixed, remove this permission ({ticket})"
        );
        assert!(message.contains(&cue), "{pin:?}: {message}");
        assert_eq!(pin.still_reproduces(1), Ok(()));
    }
}

fn state(lsn: u64, op_digest: u64, segments: usize) -> CanonicalWalState {
    CanonicalWalState {
        lsn,
        op_digest,
        segments: Some(segments),
    }
}

#[test]
fn a_layout_difference_outside_the_pin_is_rejected() {
    let clean = state(3, 9, 2);
    assert_eq!(
        decide_layout(false, &clean, &clean),
        Ok(LayoutVerdict::Same)
    );
    assert_eq!(
        decide_layout(true, &state(3, 9, 1), &clean),
        Ok(LayoutVerdict::PinnedShortfall)
    );
    // Not fired: a short count without a kill is no pinned defect.
    let refusal = decide_layout(false, &state(3, 9, 1), &clean).unwrap_err();
    assert!(refusal.contains("REL8-4373"), "{refusal}");
    // A shortfall of two, or a surplus, is not the pinned shape.
    assert!(decide_layout(true, &state(3, 9, 0), &clean).is_err());
    assert!(decide_layout(true, &state(3, 9, 3), &clean).is_err());
    // An LSN or digest difference is never covered, with the pin active.
    let lsn = decide_layout(true, &state(2, 9, 1), &clean).unwrap_err();
    assert!(lsn.contains("a commit was lost or changed"), "{lsn}");
    let digest = decide_layout(true, &state(3, 8, 1), &clean).unwrap_err();
    assert!(digest.contains("a commit was lost or changed"), "{digest}");
    assert!(decide_layout(false, &state(2, 9, 2), &clean).is_err());
}

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|name| name.to_string()).collect()
}

#[test]
fn litter_outside_the_pin_is_rejected() {
    let clean = names(&["00000001.log", "00000002.log"]);
    let tmp = |extra: &[&str]| {
        let mut all = names(&["00000001.log"]);
        all.extend(names(extra));
        all
    };
    assert_eq!(
        decide_litter(true, &clean, &clean),
        Ok(LitterVerdict::Clean)
    );
    assert_eq!(
        decide_litter(true, &tmp(&["00000001.log.tmp-ab12"]), &clean),
        Ok(LitterVerdict::PinnedTmp { files: 1 })
    );
    // Litter without a fired kill.
    let refusal = decide_litter(false, &tmp(&["00000001.log.tmp-ab12"]), &clean).unwrap_err();
    assert!(refusal.contains("REL8-4374"), "{refusal}");
    // A stray name that is not a temporary segment file.
    assert!(decide_litter(true, &tmp(&["junk.bin"]), &clean).is_err());
    assert!(decide_litter(true, &tmp(&["00000001.log.bak"]), &clean).is_err());
    assert!(decide_litter(true, &tmp(&["00000001.log.tmp-"]), &clean).is_err());
    // A temporary file of a segment a clean open does not list.
    assert!(decide_litter(true, &tmp(&["00000009.log.tmp-ab12"]), &clean).is_err());
    // A second file for one segment.
    assert!(decide_litter(
        true,
        &tmp(&["00000001.log.tmp-ab12", "00000001.log.tmp-cd34"]),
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
                "after a pinned open defect the log replays {got:?} {what}, not {want:?}: a record was lost or misordered; engine defect, never covered by the pin, file it with this transition sequence"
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

/// On the twin a pinned killed open left (one segment short, or with a
/// temporary file beside the log): append, sync, rotate, append, sync, then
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

/// After each pinned open (every budget the scan measured a pin at), the log
/// takes an append, a rotation and another append, and replays 1, 2, 3 live
/// and after a power cut: nothing is lost or misordered.
#[test]
fn a_log_left_by_a_pinned_open_stays_usable() {
    let mut found = scan();
    let pinned: Vec<usize> = found
        .shortfall
        .iter()
        .chain(&found.litter)
        .copied()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    require_pinned(OpenPin::Layout, found.shortfall.len());
    for after in pinned {
        let (_, run) = &mut found.runs[after];
        follow_on(run, false).unwrap_or_else(|failure| panic!("n = {after}: {failure}"));
    }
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
    let found = scan();
    let after = *found.shortfall.first().expect("a pinned shortfall");
    let mut again = run_killed_open(&torn_append_image(), "wal", 0, after);
    let failure = follow_on(&mut again, true).expect_err("a lost commit is caught");
    assert!(failure.contains("lost or misordered"), "{failure}");
}
