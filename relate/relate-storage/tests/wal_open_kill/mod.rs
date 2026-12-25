//! The kill inside the recovery open (`WalTransition::KilledOpen`): the
//! measurement its budget is drawn from, the hand-built controls on the real
//! engine, the planted model flaw, and the census of what the strategy draws.
//! Split from `wal_state_machine_proptest` to stay under the file-size cap; it
//! reuses that file's drive loops (`replay`, `replay_flawed`, `proof_run_with`).

use std::sync::Arc;

use relate_executor::RedoOp;
use relate_storage::{MemoryVfs, Vfs, Wal};
use relate_test_support::crash_vfs::{
    crash_image, CrashPolicy, CrashState, CrashVfs, EntryDurability, Persistence,
};

use super::proptest_support::open_calls;
use super::proptest_support::wal_model::{KilledStep, WalTransition, OPEN_CALLS};
use super::replay;

mod pins;

fn node(id: i64) -> Vec<RedoOp> {
    vec![RedoOp::CreateNode {
        id,
        labels: Default::default(),
        properties: Default::default(),
    }]
}

/// Builds the disk a restart finds.
type Scenario = Box<dyn Fn() -> Arc<CrashVfs>>;

/// A disk after one commit and a step whose process was killed after `after`
/// calls inside it (or no kill: `None`), then revived, with whether the kill
/// really fired (a budget the step outlives is spent nowhere).
fn disk(kill: Option<(&str, usize)>, power_cut: bool) -> (Arc<CrashVfs>, bool) {
    let crash = CrashVfs::over(Arc::new(MemoryVfs::new()), true);
    let vfs: Arc<dyn Vfs> = Arc::clone(&crash) as _;
    let mut wal = Wal::open(Arc::clone(&vfs), "wal", 0).expect("open");
    wal.append_commit(1, &node(1)).expect("append");
    let mut fired = false;
    if let Some((step, after)) = kill {
        crash.arm_crash_after(after);
        let outcome = match step {
            "append" => wal.append_commit(2, &node(2)),
            "rotate" => wal.rotate().map(|_| 0),
            "relaxed" => wal.rotate_relaxed().map(|_| 0),
            other => panic!("unknown step {other}"),
        };
        fired = crash.state() == CrashState::Dead;
        assert_eq!(
            outcome.is_err(),
            fired,
            "the {step} step failed on its own, or survived a kill that fired: {outcome:?}"
        );
        crash.revive();
    }
    if !power_cut {
        return (crash, fired);
    }
    let trace = crash.trace();
    let policy = CrashPolicy::pessimistic(EntryDurability::FileSyncPersists);
    let image =
        crash_image(&trace, trace.len(), &Persistence::PowerLoss, &policy).expect("power image");
    (
        CrashVfs::over_image(&image, true).expect("seed the cut disk"),
        fired,
    )
}

/// The most relaxed segments the measuring chain builds: each closed segment
/// a relaxed rotation leaves unsynced costs the next open one barrier, so the
/// open's calls grow with the chain.
const RELAXED_CHAIN: usize = 9;

/// A disk after one commit, `relaxed` rotations without a barrier each
/// followed by a commit, and a kill after one call inside one more append:
/// the longest repairing opens the state machine's runs reach.
fn relaxed_chain_disk(relaxed: usize) -> (Arc<CrashVfs>, bool) {
    let crash = CrashVfs::over(Arc::new(MemoryVfs::new()), true);
    let vfs: Arc<dyn Vfs> = Arc::clone(&crash) as _;
    let mut wal = Wal::open(Arc::clone(&vfs), "wal", 0).expect("open");
    wal.append_commit(1, &node(1)).expect("append");
    for lsn in 2..2 + relaxed as u64 {
        wal.rotate_relaxed().expect("rotate");
        wal.append_commit(lsn, &node(lsn as i64)).expect("append");
    }
    crash.arm_crash_after(1);
    let outcome = wal.append_commit(2 + relaxed as u64, &node(0));
    let fired = crash.state() == CrashState::Dead;
    assert_eq!(
        outcome.is_err(),
        fired,
        "the append failed on its own, or survived a kill that fired: {outcome:?}"
    );
    crash.revive();
    (crash, fired)
}

/// The budget `KilledOpen` draws below is the most mutating calls an open of a
/// disk a kill or a cut left was measured making; a clean disk makes one.
#[test]
fn an_open_makes_at_most_open_calls_mutating_calls() {
    let mut worst = 0;
    let mut report = Vec::new();
    let mut scenarios: Vec<(String, Scenario)> = vec![
        ("clean".into(), Box::new(|| disk(None, false).0)),
        ("power cut".into(), Box::new(|| disk(None, true).0)),
    ];
    for step in ["append", "rotate", "relaxed"] {
        for after in 0..8 {
            for cut in [false, true] {
                // A budget the step outlives kills nothing: not a kill scenario.
                if disk(Some((step, after)), cut).1 {
                    scenarios.push((
                        format!("kill {step}@{after} cut={cut}"),
                        Box::new(move || disk(Some((step, after)), cut).0),
                    ));
                }
            }
        }
    }
    for relaxed in 0..=RELAXED_CHAIN {
        assert!(
            relaxed_chain_disk(relaxed).1,
            "the kill in the last append fires"
        );
        scenarios.push((
            format!("relaxed chain {relaxed}"),
            Box::new(move || relaxed_chain_disk(relaxed).0),
        ));
    }
    for (name, build) in &scenarios {
        let calls = open_calls(build.as_ref(), "wal", 0);
        report.push(format!("{name}: {calls}"));
        worst = worst.max(calls);
    }
    eprintln!("open mutating calls: worst {worst}; {}", report.join(", "));
    assert_eq!(
        open_calls(&|| disk(None, false).0, "wal", 0),
        1,
        "an open of a clean disk makes one mutating call: a budget above it is never spent there"
    );
    assert_eq!(
        worst, OPEN_CALLS,
        "the worst open made {worst} mutating calls: set OPEN_CALLS to it in wal_model.rs"
    );
}

/// A kill inside the open, at every budget below the bound, after the kills
/// and the cut that leave something to repair, then an append and a reload:
/// the harness holds the second open to a clean open of the same disk.
#[test]
fn a_killed_open_agrees_with_a_clean_open_at_every_budget() {
    use WalTransition::{AppendCommit, Killed, KilledOpen, PowerCut, Reload};
    let n = node;
    for k in 0..OPEN_CALLS {
        for after in 0..4 {
            replay(vec![
                AppendCommit(n(0)),
                Killed(KilledStep::Append(n(1)), after),
                KilledOpen(k),
                AppendCommit(n(2)),
                Reload,
            ]);
        }
        replay(vec![
            AppendCommit(n(0)),
            PowerCut,
            KilledOpen(k),
            AppendCommit(n(1)),
            Reload,
        ]);
        replay(vec![
            AppendCommit(n(0)),
            WalTransition::RotateRelaxed,
            AppendCommit(n(1)),
            PowerCut,
            KilledOpen(k),
            KilledOpen(k),
            AppendCommit(n(2)),
            Reload,
        ]);
        replay(vec![
            AppendCommit(n(0)),
            Killed(KilledStep::Rotate, 1),
            KilledOpen(k),
            Reload,
        ]);
    }
}

/// A model that predicts a kill inside the open loses the last commit is
/// caught on the real engine (the second open keeps it), while the honest
/// model passes the same sequences.
#[test]
fn a_model_that_loses_a_commit_to_a_killed_open_is_caught() {
    use super::proptest_support::wal_model::ModelFlaw;
    use super::replay_flawed;
    use WalTransition::{AppendCommit, Killed, KilledOpen};

    let steps = vec![
        AppendCommit(node(0)),
        Killed(KilledStep::Append(node(1)), 1),
        KilledOpen(3),
        AppendCommit(node(2)),
    ];
    replay_flawed(ModelFlaw::None, steps.clone()).expect("the honest model passes");
    let failure = replay_flawed(ModelFlaw::KilledOpenLosesLastCommit, steps)
        .expect_err("a model that loses a commit to the open is caught");
    assert!(
        failure.contains("diverged from the reference model"),
        "{failure}"
    );
}

/// The least share of generated sequences that must hold a kill inside the
/// open.
const OPEN_KILL_FLOOR_PERCENT: usize = 5;

/// The least number of kills that must really fire inside an open over the
/// suite's cases.
const OPEN_KILL_FIRED_FLOOR: usize = 10;

/// The least number of kills that must fire at a budget `n >= 1` (the process
/// dies at call two or later): a run whose every fired kill is at `n = 0` only
/// ever kills the first call, before the open repaired anything.
const OPEN_KILL_BEYOND_FIRST_FLOOR: usize = 1;

/// The least number of kills that must fire inside an open that has a torn
/// tail to repair: an open of an already-repaired disk makes only the calls of
/// a clean one, so a kill there never reaches the repair.
const OPEN_KILL_REPAIRING_FLOOR: usize = 10;

/// The census floors: `Err` names the floor the tally is under and the fix.
fn open_kill_floors(tally: &super::RunTally) -> Result<(), String> {
    if tally.with_killed_open * 100 < tally.cases * OPEN_KILL_FLOOR_PERCENT {
        return Err(format!(
            "KilledOpen is drawn in {} of {} sequences, below {OPEN_KILL_FLOOR_PERCENT}%: raise its weight in WalReferenceModel::transitions",
            tally.with_killed_open, tally.cases
        ));
    }
    if tally.open_kills.fired < OPEN_KILL_FIRED_FLOOR {
        return Err(format!(
            "{} of {} kills inside an open fired, below {OPEN_KILL_FIRED_FLOOR}: draw the budget below OPEN_CALLS (re-measure it) so the process dies inside the open",
            tally.open_kills.fired, tally.open_kills.drawn
        ));
    }
    if tally.open_kills.fired_beyond_first_call() < OPEN_KILL_BEYOND_FIRST_FLOOR {
        return Err(format!(
            "{} kills fired inside an open, none at a budget n >= 1 (fired by n: {:?}): the process only ever died at the open's first call; spread the budget over 0..OPEN_CALLS in WalReferenceModel::transitions",
            tally.open_kills.fired, tally.open_kills.fired_by_budget
        ));
    }
    if tally.open_kills.fired_repairing < OPEN_KILL_REPAIRING_FLOOR {
        return Err(format!(
            "{} of {} kills inside an open fired where the open had a torn tail to repair, below {OPEN_KILL_REPAIRING_FLOOR}: a killed open must run on the pre-repair image a kill or a cut left (WalSut::pre_repair), not on a disk an open already repaired",
            tally.open_kills.fired_repairing, tally.open_kills.fired
        ));
    }
    Ok(())
}

/// A passing random run says something about the open only if the strategy
/// draws the kill and the process really dies inside the open: the suite's own
/// cases, on the real engine, clear both floors, and a strategy arm that never
/// fires or that is a plain reload does not.
#[test]
fn the_strategy_kills_inside_the_open_and_the_census_notices_when_it_does_not() {
    use super::proptest_support::wal_model::ModelFlaw;
    use super::{proof_run_with, OpenArm, Vocabulary};

    let drawn = proof_run_with(ModelFlaw::None, Vocabulary::Full, OpenArm::Drawn)
        .expect("the honest run passes");
    eprintln!(
        "{} sequences: {} with KilledOpen, {} KilledOpen steps, {} killed inside the open",
        drawn.cases, drawn.with_killed_open, drawn.open_kills.drawn, drawn.open_kills.fired
    );
    eprintln!(
        "fired by budget n: {:?}; fired by the open's total mutating calls: {:?}; max open calls {}",
        drawn.open_kills.fired_by_budget,
        drawn.open_kills.fired_by_open_calls,
        drawn.open_kills.max_open_calls
    );
    eprintln!(
        "fired where the open had a tail to repair: {}; pin hits: layout shortfall {}, temporary-file litter {}",
        drawn.open_kills.fired_repairing, drawn.open_kills.layout_pins, drawn.open_kills.litter_pins
    );
    open_kill_floors(&drawn).expect("the drawn strategy clears the census floors");
    for arm in [OpenArm::NeverFires, OpenArm::PlainReload, OpenArm::OnlyZero] {
        let tally = proof_run_with(ModelFlaw::None, Vocabulary::Full, arm)
            .expect("the mutated arm still passes the model");
        let refusal = open_kill_floors(&tally)
            .expect_err("the census must notice an arm that never kills inside the open");
        eprintln!("{arm:?}: {refusal}");
    }
}
