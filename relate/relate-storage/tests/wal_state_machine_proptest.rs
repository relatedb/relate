//! WAL state-machine property suite (ADR-0268).
//!
//! Drives `proptest-state-machine`'s [`prop_state_machine!`] macro over the
//! reference model in [`proptest_support::wal_model`]: every case is a random
//! interleaving of the WAL transitions — [`AppendCommit`], [`Rotate`],
//! [`Sync`], [`Checkpoint`] (a real publication), [`Reload`], a power cut and a
//! kill inside a step — applied both to a real `Wal` on a
//! `MemoryVfs` and to the pure [`WalReferenceModel`]. After every transition
//! the harness asserts the real WAL's canonical state (LSN, resident-record
//! digest, live segment count) equals the model's prediction, so any divergence
//! is reported with the transition sequence that produced it.
//!
//! The macro expands to a `proptest!` case whose input is the model's
//! `sequential_strategy`, and `StateMachineTest::test_sequential` calls
//! `check_invariants` after each transition — that is what makes the model/real
//! agreement a per-transition assertion rather than an end-of-run check.
//!
//! Case count comes from [`proptest_support::config`] (256, the pinned
//! default); the length range `1..=MAX_TRANSITIONS` allows up to 64 sequential
//! transitions per case. The lower bound is 1 because `proptest-state-machine`
//! 0.8 panics with a `max_size - 1` underflow when the sequential size range
//! can sample 0, so a 0 lower bound would panic; see the note in
//! [`proptest_support::wal_model`].
//!
//! [`AppendCommit`]: proptest_support::wal_model::WalTransition::AppendCommit
//! [`Rotate`]: proptest_support::wal_model::WalTransition::Rotate
//! [`Sync`]: proptest_support::wal_model::WalTransition::Sync
//! [`Checkpoint`]: proptest_support::wal_model::WalTransition::Checkpoint
//! [`AppendMany`] and [`Follow`] drive a read-only follower beside the writer
//! (`proptest_support::follow_model`): after each `Follow` the batches it was
//! handed are held to the model's commits (bound, continuity, monotonic
//! cursor), and the controls at the end of this file prove each assertion
//! rejects the input it exists for.
//!
//! [`AppendMany`]: proptest_support::wal_model::WalTransition::AppendMany
//! [`Follow`]: proptest_support::wal_model::WalTransition::Follow
//! [`Reload`]: proptest_support::wal_model::WalTransition::Reload
//! [`WalReferenceModel`]: proptest_support::wal_model::WalReferenceModel

mod proptest_support;
mod wal_open_kill;

use proptest_support::follow_model::PinnedDefect;
use proptest_support::wal_model::ModelFlaw;
use proptest_support::wal_sut::WalStateMachineTest;

/// Upper bound on the number of transitions in a single case. Long enough to
/// hit multi-rotation, checkpoint, and reload sequences; short enough to keep
/// a case cheap under the 256-case budget.
const MAX_TRANSITIONS: usize = 64;

proptest_state_machine::prop_state_machine! {
    #![proptest_config(proptest_support::config())]

    #[test]
    fn wal_state_machine(sequential 1..=MAX_TRANSITIONS => WalStateMachineTest);
}

/// After a power cut the digest is cut at the checkpoint LSN, but every commit
/// above the pin is still compared: with one commit below the pin and one
/// above it, the model's digest holds exactly the one above, and the real WAL
/// on the cut image agrees (the harness asserts the equality at each step).
#[test]
fn a_power_cut_compares_every_commit_above_the_pin() {
    use proptest_state_machine::{ReferenceStateMachine, StateMachineTest};
    use proptest_support::wal_model::{op_digest, WalModelState, WalReferenceModel, WalTransition};
    use relate_executor::RedoOp;

    let node = |id| {
        vec![RedoOp::CreateNode {
            id,
            labels: Default::default(),
            properties: Default::default(),
        }]
    };
    let steps = [
        WalTransition::AppendCommit(node(0)),
        WalTransition::Rotate,
        WalTransition::Checkpoint,
        WalTransition::AppendCommit(node(1)),
        WalTransition::PowerCut,
    ];
    let mut model = WalModelState::empty();
    let mut sut = WalStateMachineTest::init_test(&model);
    for step in steps {
        model = WalReferenceModel::apply(model, &step);
        sut = WalStateMachineTest::apply(sut, &model, step);
        WalStateMachineTest::check_invariants(&sut, &model);
    }
    assert!(!model.layout_known(), "the cut made the layout unknown");
    assert_eq!(
        model.canonical().op_digest,
        op_digest(&node(1)),
        "only the commit above the pin is compared after the cut"
    );
    assert_eq!(model.canonical().lsn, 2);
}

/// Every budget a `Killed` step draws is below the mutating calls the step
/// makes, so the process always dies inside it: the constants are the fewest
/// calls a step was measured making (a fresh WAL, a later commit, a commit in
/// a rotated segment, a barrier, a rotation of a segment holding records).
#[test]
fn a_kill_budget_is_always_spent_inside_its_step() {
    use proptest_support::wal_model::{
        APPEND_CALLS, CHECKPOINT_CALLS, ROTATE_CALLS, ROTATE_RELAXED_CALLS, SYNC_CALLS,
    };
    use relate_executor::RedoOp;
    use relate_storage::{MemoryVfs, Vfs, Wal};
    use relate_test_support::crash_vfs::CrashVfs;
    use std::sync::Arc;

    let crash = CrashVfs::over(Arc::new(MemoryVfs::new()), true);
    let vfs: Arc<dyn Vfs> = Arc::clone(&crash) as _;
    let mut wal = Wal::open(Arc::clone(&vfs), "wal", 0).expect("open");
    let node = |id| {
        vec![RedoOp::CreateNode {
            id,
            labels: Default::default(),
            properties: Default::default(),
        }]
    };
    let mut seen = crash.trace().len();
    let mut calls = || {
        let now = crash.trace().len();
        let made = now - seen;
        seen = now;
        made
    };
    let mut appends = Vec::new();
    wal.append_commit(1, &node(1)).expect("append");
    appends.push(calls());
    wal.append_commit(2, &node(2)).expect("append");
    appends.push(calls());
    wal.sync().expect("sync");
    let sync = calls();
    wal.rotate().expect("rotate");
    let rotate = calls();
    wal.append_commit(3, &node(3)).expect("append");
    appends.push(calls());
    wal.rotate().expect("rotate");
    let rotate_again = calls();
    assert!(
        appends.iter().all(|made| *made >= APPEND_CALLS),
        "{appends:?}"
    );
    assert!(sync >= SYNC_CALLS, "{sync}");
    // A checkpoint: the publication and the recycle, with segments to drop
    // and without (the pin at the tip), and twice over the same store.
    let target = relate_storage::StoreTarget::from_vfs(Arc::clone(&vfs));
    let mut checkpoints = Vec::new();
    for _ in 0..2 {
        let pin = wal.checkpoint_pin().0;
        relate_storage::checkpoint_with_lsn(&target, &relate_executor::Graph::default(), pin, None)
            .expect("checkpoint");
        wal.recycle(pin).expect("recycle");
        checkpoints.push(calls());
    }
    assert!(
        checkpoints.iter().all(|made| *made >= CHECKPOINT_CALLS),
        "{checkpoints:?}"
    );
    assert!(
        rotate.min(rotate_again) >= ROTATE_CALLS,
        "{rotate} {rotate_again}"
    );
    // A relaxed rotation issues no barrier and no magic sync: fewer calls.
    wal.append_commit(4, &node(4)).expect("append");
    calls();
    wal.rotate_relaxed().expect("rotate_relaxed");
    let relaxed = calls();
    wal.append_commit(5, &node(5)).expect("append");
    calls();
    wal.rotate_relaxed().expect("rotate_relaxed");
    let relaxed_again = calls();
    assert!(
        relaxed.min(relaxed_again) >= ROTATE_RELAXED_CALLS,
        "{relaxed} {relaxed_again}"
    );
    eprintln!("measured call counts: rotate {rotate}/{rotate_again}, relaxed rotate {relaxed}/{relaxed_again}");
}

/// The transitions a proof run replays: all of them, or without the kill
/// inside a checkpoint (the vocabulary before that step existed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Vocabulary {
    Full,
    WithoutKilledCheckpoint,
}

/// What a drawn run did, summed over its cases: the sequences, the ones with a
/// kill inside the open, and what those kills did on the real engine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RunTally {
    cases: usize,
    with_killed_open: usize,
    open_kills: proptest_support::wal_sut::OpenKills,
}

/// A mutation of the strategy's `KilledOpen` arm a census proof plants, to show
/// the census floors notice a starved or inert arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenArm {
    /// The arm as drawn.
    Drawn,
    /// A budget no open spends: the kill never fires.
    NeverFires,
    /// The arm replaced by a plain `Reload`.
    PlainReload,
    /// Every budget is zero: the kill fires, but only at the open's first call.
    OnlyZero,
}

impl OpenArm {
    fn mutate(
        self,
        transition: proptest_support::wal_model::WalTransition,
    ) -> proptest_support::wal_model::WalTransition {
        use proptest_support::wal_model::WalTransition::{KilledOpen, Reload};
        match (self, transition) {
            (Self::NeverFires, KilledOpen(_)) => KilledOpen(usize::MAX),
            (Self::PlainReload, KilledOpen(_)) => Reload,
            (Self::OnlyZero, KilledOpen(_)) => KilledOpen(0),
            (_, other) => other,
        }
    }
}

/// Replay generated sequences against a real `Wal`, with `flaw` planted in
/// the model, on a fixed seed and case count. `Err` carries the failure the
/// runner reports (the minimal sequence and the assertion text).
fn proof_run(flaw: ModelFlaw, vocabulary: Vocabulary) -> Result<(), String> {
    proof_run_with(flaw, vocabulary, OpenArm::Drawn).map(|_| ())
}

/// [`proof_run`] with the `KilledOpen` arm mutated, reporting the tally.
fn proof_run_with(
    flaw: ModelFlaw,
    vocabulary: Vocabulary,
    arm: OpenArm,
) -> Result<RunTally, String> {
    use proptest::test_runner::{Config, RngAlgorithm, RngSeed, TestRunner};
    use proptest_state_machine::{ReferenceStateMachine, StateMachineTest};
    use proptest_support::wal_model::{apply_flawed, KilledStep, WalReferenceModel, WalTransition};
    use std::cell::Cell;

    let config = Config {
        cases: 256,
        rng_seed: RngSeed::Fixed(0x5eed_0268),
        failure_persistence: None,
        ..Config::default()
    };
    let mut runner = TestRunner::new_with_rng(
        config,
        proptest::test_runner::TestRng::from_seed(RngAlgorithm::default(), &[7; 32]),
    );
    let strategy = WalReferenceModel::sequential_strategy(1..=MAX_TRANSITIONS);
    let tally = Cell::new(RunTally::default());
    runner
        .run(&strategy, |(initial, transitions, _)| {
            let mut model = initial;
            let mut sut = WalStateMachineTest::init_test(&model);
            let mut run = tally.get();
            run.cases += 1;
            for transition in transitions {
                let skipped =
                    matches!(transition, WalTransition::Killed(KilledStep::Checkpoint, _))
                        && vocabulary == Vocabulary::WithoutKilledCheckpoint;
                if skipped {
                    continue;
                }
                let transition = arm.mutate(transition);
                model = apply_flawed(model, &transition, flaw);
                sut = WalStateMachineTest::apply(sut, &model, transition);
                WalStateMachineTest::check_invariants(&sut, &model);
            }
            run.with_killed_open += usize::from(sut.open_kills.drawn > 0);
            run.open_kills.absorb(&sut.open_kills);
            tally.set(run);
            Ok(())
        })
        .map_err(|failure| failure.to_string())?;
    Ok(tally.get())
}

/// How many of the pull-request run's generated sequences hold a relaxed
/// rotation, and how many a kill inside one, drawn from the strategy alone
/// (no WAL involved), over the same case count and seed the suite runs.
fn relaxed_rotation_draws() -> (usize, usize, usize) {
    use proptest::test_runner::{Config, RngAlgorithm, RngSeed, TestRng, TestRunner};
    use proptest_state_machine::ReferenceStateMachine;
    use proptest_support::wal_model::{KilledStep, WalReferenceModel, WalTransition};
    use std::cell::Cell;

    let config = Config {
        cases: 256,
        rng_seed: RngSeed::Fixed(0x5eed_0268),
        failure_persistence: None,
        ..Config::default()
    };
    let mut runner = TestRunner::new_with_rng(
        config,
        TestRng::from_seed(RngAlgorithm::default(), &[7; 32]),
    );
    let strategy = WalReferenceModel::sequential_strategy(1..=MAX_TRANSITIONS);
    let (cases, relaxed, killed) = (Cell::new(0), Cell::new(0), Cell::new(0));
    runner
        .run(&strategy, |(_, transitions, _)| {
            cases.set(cases.get() + 1);
            relaxed.set(
                relaxed.get()
                    + usize::from(
                        transitions
                            .iter()
                            .any(|t| matches!(t, WalTransition::RotateRelaxed)),
                    ),
            );
            killed.set(
                killed.get()
                    + usize::from(
                        transitions.iter().any(|t| {
                            matches!(t, WalTransition::Killed(KilledStep::RotateRelaxed, _))
                        }),
                    ),
            );
            Ok(())
        })
        .expect("drawing sequences never fails");
    (cases.get(), relaxed.get(), killed.get())
}

/// A passing random run says something about the relaxed rotation only if the
/// strategy draws it: a later change to the weights or to the layout-known
/// branch must not starve the transition or the kill inside it.
#[test]
fn the_strategy_draws_the_relaxed_rotation_and_a_kill_inside_it() {
    let (cases, relaxed, killed) = relaxed_rotation_draws();
    eprintln!("{cases} sequences: {relaxed} with RotateRelaxed, {killed} with a kill inside it");
    assert!(
        relaxed * 100 >= cases * RELAXED_FLOOR_PERCENT,
        "RotateRelaxed is drawn in {relaxed} of {cases} sequences, below {RELAXED_FLOOR_PERCENT}%: raise its weight in WalReferenceModel::transitions"
    );
    assert!(
        killed >= KILLED_RELAXED_FLOOR,
        "a kill inside RotateRelaxed is drawn in {killed} of {cases} sequences, below {KILLED_RELAXED_FLOOR}: raise its weight in WalReferenceModel::transitions"
    );
}

/// The least share of generated sequences that must hold a relaxed rotation.
const RELAXED_FLOOR_PERCENT: usize = 5;

/// The least number of generated sequences that must hold a kill inside one.
const KILLED_RELAXED_FLOOR: usize = 1;

/// The kill inside a checkpoint reaches both outcomes of the publication: a
/// model that insists the pin advanced, and one that insists it did not, are
/// each caught (the honest model passes the same seed). Neither flaw can be
/// planted without the step, so the old vocabulary passes them: the step, not
/// the sequence length, is what exposes a wrong model of the publication.
#[test]
fn a_killed_checkpoint_exposes_a_model_that_decides_the_pin() {
    proof_run(ModelFlaw::None, Vocabulary::Full).expect("the honest model passes the seed");
    for flaw in [ModelFlaw::PinAlwaysAdvances, ModelFlaw::PinNeverAdvances] {
        let failure = proof_run(flaw, Vocabulary::Full)
            .expect_err("a model that decides the pin is caught by a killed checkpoint");
        eprintln!("{flaw:?}: {failure}");
        proof_run(flaw, Vocabulary::WithoutKilledCheckpoint)
            .expect("without the step the flaw is never planted");
    }
}

/// Replay a hand-built sequence through the model and the real WAL, checking
/// the invariants after every step; the SUT comes back for inspection.
fn replay(
    steps: Vec<proptest_support::wal_model::WalTransition>,
) -> proptest_support::wal_sut::WalSut {
    use proptest_state_machine::{ReferenceStateMachine, StateMachineTest};
    use proptest_support::wal_model::{WalModelState, WalReferenceModel};

    let mut model = WalModelState::empty();
    let mut sut = WalStateMachineTest::init_test(&model);
    for step in steps {
        model = WalReferenceModel::apply(model, &step);
        sut = WalStateMachineTest::apply(sut, &model, step);
        WalStateMachineTest::check_invariants(&sut, &model);
    }
    sut
}

/// A pinned defect's control fails with the permission's own removal cue when
/// the sequence no longer drives the defect.
fn require_pinned(defect: PinnedDefect, hits: usize) {
    if let Err(fixed) = defect.still_reproduces(hits) {
        panic!("{fixed}");
    }
}

/// A backlog past the bound needs more than one poll: with the follower open
/// before 1100 commits, the next follow is handed [1024, 76], not one batch.
#[test]
fn a_backlog_past_the_bound_arrives_over_successive_polls() {
    use proptest_support::wal_model::WalTransition::{AppendMany, Follow};

    let sut = replay(vec![Follow, AppendMany(1100), Follow]);
    assert_eq!(
        sut.follower.last_batches(),
        [1024, 76],
        "1100 commits must reach the follower as a full batch and the rest"
    );
    assert_eq!(sut.follower.gaps(), 0);
}

/// A follower that consumed a segment before a checkpoint recycled it never
/// sees a `Gap`; one that had not, is handed a `Gap` and reopens fresh.
#[test]
fn a_gap_comes_only_from_a_recycle_the_follower_had_not_consumed() {
    use proptest_support::wal_model::WalTransition::{AppendMany, Checkpoint, Follow, Rotate};

    let consumed = replay(vec![
        Follow,
        AppendMany(3),
        Follow,
        Rotate,
        Checkpoint,
        AppendMany(2),
        Follow,
    ]);
    assert_eq!(consumed.follower.gaps(), 0, "a consumed segment is no gap");
    assert_eq!(consumed.follower.last_batches(), [2]);

    let behind = replay(vec![
        Follow,
        AppendMany(3),
        Rotate,
        AppendMany(2),
        Checkpoint,
        Follow,
        AppendMany(4),
        Follow,
    ]);
    assert_eq!(
        behind.follower.gaps(),
        1,
        "an unconsumed recycled segment is a gap"
    );
    assert_eq!(
        behind.follower.last_batches(),
        [4],
        "after the Gap the reopened follower continues from its new start"
    );
}

/// The pinned defect: a kill that tears a segment's first frame leaves a
/// frameless leftover the follower can rest in; after a checkpoint recycles
/// the records it had not consumed, `poll_follow` answers `Idle` where a `Gap`
/// is owed (`follow_walk` skips its lost-records test while the cursor's
/// segment exists). Red with "no longer reproduces" once the engine yields the
/// `Gap`: remove the short-idle permission in `follow_model.rs` and this test.
#[test]
fn a_short_idle_pins_the_recycled_leftover_defect() {
    use proptest_support::wal_model::KilledStep;
    use proptest_support::wal_model::WalTransition::{
        AppendCommit, Checkpoint, Follow, Killed, Rotate,
    };
    use relate_executor::RedoOp;

    let node = vec![RedoOp::CreateNode {
        id: 1,
        labels: Default::default(),
        properties: Default::default(),
    }];
    let sut = replay(vec![
        Follow,
        Killed(KilledStep::Append(node.clone()), 2),
        AppendCommit(node),
        Rotate,
        Checkpoint,
        Follow,
    ]);
    assert_eq!(
        sut.follower.short_idles() + sut.follower.gaps(),
        1,
        "the follower must be told, by a Gap or the pinned short Idle"
    );
    require_pinned(PinnedDefect::ShortIdle, sut.follower.short_idles());
}

/// The second pinned defect: a follower opened over the same leftover starts
/// at the checkpoint LSN with its cursor below it, and the first `Idle` poll
/// commits the lower LSN. Red with "no longer reproduces" once the engine
/// keeps the committed LSN: remove the regression permission in
/// `follow_model.rs` and this test.
#[test]
fn a_follower_lsn_regression_pins_the_leftover_defect() {
    use proptest_support::wal_model::KilledStep;
    use proptest_support::wal_model::WalTransition::{AppendCommit, Checkpoint, Follow, Killed};

    let sut = replay(vec![
        AppendCommit(vec![]),
        Checkpoint,
        Killed(KilledStep::Append(vec![]), 1),
        Checkpoint,
        Follow,
    ]);
    require_pinned(PinnedDefect::LsnRegression, sut.follower.lsn_regressions());
    assert_eq!(sut.follower.lsn_regressions(), 1);
}

/// The third pinned defect: after a kill the walk restarts at the leftover
/// segment and `poll_follow` returns a storage error where a `Gap` or `Idle`
/// is owed. Red with "no longer reproduces" once the engine answers: remove
/// the poll-error permission in `follow_model.rs` and this test.
#[test]
fn a_follower_poll_error_pins_the_leftover_defect() {
    use proptest_support::wal_model::KilledStep;
    use proptest_support::wal_model::WalTransition::{AppendCommit, Checkpoint, Follow, Killed};

    let sut = replay(vec![
        AppendCommit(vec![]),
        Killed(KilledStep::Checkpoint, 4),
        Killed(KilledStep::Append(vec![]), 1),
        Follow,
        Checkpoint,
        Follow,
    ]);
    require_pinned(PinnedDefect::PollError, sut.follower.poll_errors());
    assert_eq!(sut.follower.poll_errors(), 1);
}

/// The follower's cursor and continuity survive a writer reload.
#[test]
fn a_writer_reload_does_not_move_the_follower() {
    use proptest_support::wal_model::WalTransition::{AppendMany, Follow, Reload};

    let sut = replay(vec![
        Follow,
        AppendMany(5),
        Follow,
        Reload,
        AppendMany(5),
        Reload,
        Follow,
    ]);
    assert_eq!(sut.follower.last_batches(), [5]);
    assert_eq!(sut.follower.gaps(), 0);
}

mod follow_check_controls {
    //! The assertion helper rejects what it exists to reject: each control
    //! feeds it one crafted bad input and expects the rule's own message.

    use super::proptest_support::follow_model::{
        check_follow_batches, CursorPos, Delivered, FOLLOW_BATCH_RECORDS,
    };

    fn records(lsns: std::ops::RangeInclusive<u64>) -> Vec<Delivered> {
        lsns.map(|lsn| (lsn, lsn * 7)).collect()
    }

    fn cursor(lsn: u64, seg_id: u32, offset: u64) -> CursorPos {
        CursorPos {
            lsn,
            seg_id,
            offset,
        }
    }

    #[test]
    fn a_good_follow_is_accepted() {
        let expected = records(1..=1100);
        let batches = vec![records(1..=1024), records(1025..=1100)];
        let cursors = [cursor(1024, 1, 9_000), cursor(1100, 1, 9_500)];
        assert_eq!(
            check_follow_batches(&expected, &batches, &cursors, Some(cursor(0, 1, 8))),
            Ok(())
        );
        assert_eq!(check_follow_batches(&[], &[], &[], None), Ok(()));
    }

    #[test]
    fn an_oversized_batch_is_rejected() {
        let expected = records(1..=1025);
        let batches = vec![records(1..=1025)];
        assert_eq!(FOLLOW_BATCH_RECORDS, 1024);
        let failure =
            check_follow_batches(&expected, &batches, &[cursor(1025, 1, 9)], None).unwrap_err();
        assert!(failure.contains("batch bound broken"), "{failure}");
        assert!(failure.contains("1025"), "{failure}");
    }

    #[test]
    fn a_gap_is_rejected() {
        let expected = records(1..=4);
        let batches = vec![vec![(1, 7), (2, 14), (4, 28)]];
        let failure =
            check_follow_batches(&expected, &batches, &[cursor(4, 1, 9)], None).unwrap_err();
        assert!(failure.contains("gap, record 4"), "{failure}");
    }

    #[test]
    fn a_duplicate_is_rejected() {
        let expected = records(1..=3);
        let batches = vec![records(1..=2), records(2..=3)];
        let cursors = [cursor(2, 1, 9), cursor(3, 1, 12)];
        let failure = check_follow_batches(&expected, &batches, &cursors, None).unwrap_err();
        assert!(failure.contains("duplicate record 2"), "{failure}");
    }

    #[test]
    fn a_missing_tail_and_a_wrong_payload_are_rejected() {
        let expected = records(1..=3);
        let short = check_follow_batches(&expected, &[records(1..=2)], &[cursor(2, 1, 9)], None)
            .unwrap_err();
        assert!(short.contains("reached Idle after 2 of 3"), "{short}");
        let wrong = check_follow_batches(
            &expected,
            &[vec![(1, 7), (2, 15), (3, 21)]],
            &[cursor(3, 1, 9)],
            None,
        )
        .unwrap_err();
        assert!(wrong.contains("other ops"), "{wrong}");
    }

    #[test]
    fn a_cursor_regression_is_rejected() {
        let expected = records(3..=4);
        let batches = vec![records(3..=4)];
        for (earlier, now, moved) in [
            (cursor(2, 1, 9), cursor(4, 1, 5), "offset 9 -> 5"),
            (cursor(2, 2, 9), cursor(4, 1, 99), "segment 2 -> 1"),
            (cursor(9, 1, 9), cursor(4, 1, 99), "lsn 9 -> 4"),
        ] {
            let failure =
                check_follow_batches(&expected, &batches, &[now], Some(earlier)).unwrap_err();
            assert!(failure.contains("cursor moved back"), "{failure}");
            assert!(failure.contains(moved), "{failure}");
        }
        let torn =
            check_follow_batches(&expected, &batches, &[cursor(3, 1, 99)], None).unwrap_err();
        assert!(torn.contains("disagrees with its batch"), "{torn}");
    }
}

mod pinned_defect_controls {
    //! The three permissions are narrow, and each goes red the moment the
    //! engine stops showing its defect.

    use super::proptest_support::follow_model::{
        permits_lsn_regression, permits_poll_error, permits_short_idle, Leftover, PinnedDefect,
    };
    use super::proptest_support::wal_model::KillHistory;

    const FIXED: &str =
        "no longer reproduces: the engine defect is fixed, remove this permission (REL8-4326)";
    const POLL_ERROR: &str = "storage error: non-increasing or unsupported WAL commit timestamp";

    #[test]
    fn a_fixed_engine_turns_each_pin_red_with_the_removal_cue() {
        for defect in [
            PinnedDefect::ShortIdle,
            PinnedDefect::LsnRegression,
            PinnedDefect::PollError,
        ] {
            let message = defect.still_reproduces(0).unwrap_err();
            assert!(message.contains(FIXED), "{defect:?}: {message}");
            assert_eq!(defect.still_reproduces(1), Ok(()));
        }
    }

    #[test]
    fn the_leftover_is_recognised_only_after_a_kill_with_a_recycled_record_on_disk() {
        let recognise = Leftover::recognise;
        assert_eq!(
            recognise(KillHistory::Killed, 2, 2, Some(1)),
            Leftover::Recognised
        );
        assert_eq!(
            recognise(KillHistory::Killed, 2, 2, None),
            Leftover::Recognised,
            "a frameless leftover"
        );
        assert_eq!(
            recognise(KillHistory::NoKill, 2, 2, Some(1)),
            Leftover::Absent
        );
        assert_eq!(recognise(KillHistory::Killed, 2, 1, None), Leftover::Absent);
        assert_eq!(
            recognise(KillHistory::Killed, 2, 2, Some(3)),
            Leftover::Absent,
            "nothing at or below the recycled LSN remains"
        );
        assert_eq!(
            recognise(KillHistory::Killed, 0, 2, Some(1)),
            Leftover::Absent,
            "no recycle has run"
        );
    }

    #[test]
    fn a_short_idle_without_the_leftover_is_rejected() {
        assert!(permits_short_idle(Leftover::Recognised, 1, 2, 2, 0, 1));
        assert!(!permits_short_idle(Leftover::Absent, 1, 2, 2, 0, 1));
        // The recognised leftover alone is not enough: the shape must hold.
        assert!(!permits_short_idle(Leftover::Recognised, 2, 2, 2, 0, 1));
        assert!(!permits_short_idle(Leftover::Recognised, 1, 2, 3, 0, 1));
        assert!(!permits_short_idle(Leftover::Recognised, 1, 2, 2, 1, 1));
    }

    #[test]
    fn an_lsn_regression_without_the_leftover_is_rejected() {
        assert_eq!(permits_lsn_regression(Leftover::Recognised, 1, 2), Ok(()));
        let refusal = permits_lsn_regression(Leftover::Absent, 1, 2).unwrap_err();
        assert!(refusal.contains("REL8-4326"), "{refusal}");
        assert!(permits_lsn_regression(Leftover::Recognised, 2, 2).is_err());
    }

    #[test]
    fn a_poll_error_without_the_leftover_is_rejected() {
        assert_eq!(permits_poll_error(Leftover::Recognised, POLL_ERROR), Ok(()));
        let refusal = permits_poll_error(Leftover::Absent, POLL_ERROR).unwrap_err();
        assert!(refusal.contains("REL8-4326"), "{refusal}");
        assert!(permits_poll_error(Leftover::Recognised, "storage error: disk full").is_err());
    }
}

/// A hand-built sequence with `flaw` planted in the model, replayed against
/// the real `Wal`: `Err` carries the divergence the harness reported.
fn replay_flawed(
    flaw: ModelFlaw,
    steps: Vec<proptest_support::wal_model::WalTransition>,
) -> Result<(), String> {
    use proptest_state_machine::StateMachineTest;
    use proptest_support::wal_model::{apply_flawed, WalModelState};

    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut model = WalModelState::empty();
        let mut sut = WalStateMachineTest::init_test(&model);
        for step in steps {
            model = apply_flawed(model, &step, flaw);
            sut = WalStateMachineTest::apply(sut, &model, step);
            WalStateMachineTest::check_invariants(&sut, &model);
        }
    }))
    .map_err(|payload| {
        payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default()
    })
}

fn relaxed_node(id: i64) -> Vec<relate_executor::RedoOp> {
    vec![relate_executor::RedoOp::CreateNode {
        id,
        labels: Default::default(),
        properties: Default::default(),
    }]
}

/// A relaxed rotation interleaved with every step that can follow it (an
/// append, a reload, a sync, a checkpoint, a cut, a kill inside it or in a
/// later append) agrees with the model on the real engine.
#[test]
fn a_relaxed_rotation_agrees_with_the_model_across_its_interleavings() {
    use proptest_support::wal_model::KilledStep;
    use proptest_support::wal_model::WalTransition::{
        AppendCommit, Checkpoint, Killed, PowerCut, Reload, RotateRelaxed, Sync,
    };
    use proptest_support::wal_model::ROTATE_RELAXED_CALLS;

    let n = relaxed_node;
    replay(vec![
        AppendCommit(n(0)),
        RotateRelaxed,
        AppendCommit(n(1)),
        Reload,
    ]);
    replay(vec![
        AppendCommit(n(0)),
        RotateRelaxed,
        Killed(KilledStep::Append(n(1)), 1),
        Reload,
        AppendCommit(n(2)),
    ]);
    replay(vec![
        AppendCommit(n(0)),
        RotateRelaxed,
        Checkpoint,
        PowerCut,
    ]);
    replay(vec![AppendCommit(n(0)), RotateRelaxed, Sync, PowerCut]);
    replay(vec![
        AppendCommit(n(0)),
        RotateRelaxed,
        AppendCommit(n(1)),
        PowerCut,
        AppendCommit(n(2)),
        RotateRelaxed,
        Checkpoint,
        PowerCut,
    ]);
    for after in 0..ROTATE_RELAXED_CALLS {
        replay(vec![
            AppendCommit(n(0)),
            Killed(KilledStep::RotateRelaxed, after),
            Reload,
            AppendCommit(n(1)),
            RotateRelaxed,
            Reload,
        ]);
    }
}

/// A model that mispredicts the relaxed rotation is caught by the controls
/// that exist for it, while the honest model passes the same sequences: a
/// segment count that ignores the rotation, and a closed segment predicted
/// lost by a power cut though each of its commits was barriered by its append.
#[test]
fn a_model_that_mispredicts_the_relaxed_rotation_is_caught() {
    use proptest_support::wal_model::WalTransition::{AppendCommit, PowerCut, RotateRelaxed, Sync};

    let n = relaxed_node;
    let count = vec![AppendCommit(n(0)), RotateRelaxed];
    let lost = vec![AppendCommit(n(0)), RotateRelaxed, Sync, PowerCut];
    for steps in [&count, &lost] {
        replay_flawed(ModelFlaw::None, steps.clone()).expect("the honest model passes");
    }
    let failure = replay_flawed(ModelFlaw::RelaxedRotationAddsNoSegment, count)
        .expect_err("a model with no new segment is caught");
    assert!(
        failure.contains("diverged from the reference model"),
        "{failure}"
    );
    let failure = replay_flawed(ModelFlaw::RelaxedClosedSegmentLostOnCut, lost)
        .expect_err("a model that loses the closed segment on a cut is caught");
    assert!(
        failure.contains("diverged from the reference model"),
        "{failure}"
    );
}
