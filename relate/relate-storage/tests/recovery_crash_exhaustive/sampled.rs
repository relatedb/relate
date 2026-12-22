//! The sampled tier (ADR-0985): sequences too long to enumerate, drawn by
//! `proptest` from a seeded stream, over the cut alphabet plus a *kill* inside
//! a step. A kill stops the process after a drawn number of mutating calls,
//! restarts it on what it left in the trace (`CrashVfs::revive`), and goes on;
//! a power cut continues on the pessimistic image. After the last step every
//! crash point of that step is judged by the same oracle, explainer and
//! `EXPECTED_FAILURES` as the exhaustive tiers: a finding passes only as a
//! listed defect.
//!
//! Deterministic: the seed is fixed unless `PROPTEST_RNG_SEED` is set (the
//! nightly job sets it per run), no clock is read, and the store is memory-backed.

use proptest::prelude::*;
use proptest::test_runner::{Config, RngSeed};
use relate_storage::SnapshotCodecKind;
use relate_test_support::crash_vfs::PersistenceBound;

use crate::driver::{check_last_step, Located, Scope};
use crate::explain::{rotates_after_a_restart, uses_relaxed_rotation, Hyp, EXPECTED_FAILURES};
use crate::facts::CodecFacts;
use crate::oracle::{Depth, Disk, Seen};
use crate::sut::{epoch_steps, Run, Step, Stop, CUT_ALPHABET};

/// The seed every pull-request run draws from.
const PINNED_SEED: u64 = 0x5a_3b1ed;

/// The steps a kill can interrupt: a checkpoint's publication is not killed
/// mid-way (the model would have to record a half-published manifest), and a
/// restart or a cut is not a step that writes.
const KILLABLE: [Step; 4] = [Step::AppendA, Step::AppendB, Step::Sync, Step::Rotate];

/// The relaxed rotation is left to the exhaustive tiers. Its two listed
/// defects (H1's hole, H7's empty segment) compose in a long sequence into
/// images that carry both kinds at once, which no entry may admit (a strict
/// signature matches one defect alone, ADR-0985): sampling it would only
/// report listed defects as new ones.
fn sampled_steps() -> Vec<Step> {
    CUT_ALPHABET
        .iter()
        .copied()
        .filter(|step| *step != Step::RotateRelaxed)
        .collect()
}

/// One transition of a sampled sequence.
#[derive(Clone, Copy, Debug)]
enum Op {
    /// A step that runs to completion.
    Plain(Step),
    /// A killable step, the process dying after this many mutating calls (a
    /// budget the step may not use up, in which case it completes).
    Killed(Step, usize),
}

impl Op {
    fn step(self) -> Step {
        match self {
            Op::Plain(step) | Op::Killed(step, _) => step,
        }
    }
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        5 => prop::sample::select(sampled_steps()).prop_map(Op::Plain),
        3 => (prop::sample::select(&KILLABLE[..]), 0usize..40)
            .prop_map(|(step, after)| Op::Killed(step, after)),
    ]
}

fn config() -> Config {
    let mut config = Config::default();
    if matches!(config.rng_seed, RngSeed::Random) {
        config.rng_seed = RngSeed::Fixed(PINNED_SEED);
    }
    config
}

/// Whether the epoch a power cut ended holds a cause of the hole the engine
/// recovers around: the relaxed rotation (H1), or a rotation after a restart
/// (H8).
fn before_the_last_cut(steps: &[Step]) -> bool {
    let cut = steps
        .iter()
        .rposition(|step| *step == Step::PowerCut)
        .expect("a cut stopped the run");
    let epoch = epoch_steps(&steps[..cut]);
    uses_relaxed_rotation(epoch) || rotates_after_a_restart(epoch)
}

/// A defect only the sampled tier reaches: a kill the exhaustive tiers cannot
/// continue past. Listed with its ticket and a witness that must keep
/// reproducing, so the list can only shrink, like `EXPECTED_FAILURES`
/// (ADR-0985 decision 6): a defect first found by a model extension is
/// admitted on a strict signature, never class-wide.
struct SampledFailure {
    ticket: &'static str,
    summary: &'static str,
    /// The codec the witness runs under.
    codec: SnapshotCodecKind,
    /// The shortest sequence found that shows it.
    witness: &'static [Op],
    /// Whether a finding of `run` over `steps` is this defect.
    shows: fn(&Run, &[Step], &Located) -> bool,
}

const SAMPLED_FAILURES: [SampledFailure; 0] = [];

/// What a sampled sequence left: the run, the sequence it took and the
/// findings of its last step no listed hole defect explains.
struct Ran {
    run: Run,
    steps: Vec<Step>,
    unexplained: Vec<Located>,
}

/// Run `ops`. `Ok(None)` when the run ends where the model cannot judge it
/// and the stop is an allowed one; `Err` for any other stop.
fn ran(
    ops: &[Op],
    codec: SnapshotCodecKind,
    bound: &PersistenceBound,
) -> Result<Option<Ran>, String> {
    let mut run = Run::on_memory(codec);
    let mut steps = Vec::new();
    let (mut lo, mut hi) = (0, run.vfs.trace().len());
    for op in ops {
        lo = hi;
        steps.push(op.step());
        match *op {
            Op::Plain(step) => run.apply(step),
            Op::Killed(step, after) => {
                // A kill that interrupts the step restarts the process: the
                // sequence holds that restart (it adopts the segment, H8).
                if run.apply_killed(step, after) {
                    steps.push(Step::Restart);
                }
            }
        }
        hi = run.vfs.trace().len();
        if op.step() == Step::PowerCut {
            lo = hi;
        }
    }
    if let Some(stop) = run.stopped() {
        return match stop {
            Stop::StalePin => Ok(None),
            // A cut is the one image that can lose a frame beneath a later
            // one; the relaxed rotation's hole (H1), or a restart's adopted
            // segment (H8), is its only listed cause.
            Stop::CutRecoveredElsewhere if before_the_last_cut(&steps) => Ok(None),
            other => Err(format!("stopped at {other:?}: {ops:?}")),
        };
    }
    if steps.last() == Some(&Step::PowerCut) {
        return Ok(None);
    }
    let scope = Scope {
        codec,
        disk: Disk::Memory,
        bound,
        depth: Depth::Recovery,
    };
    let unexplained = check_last_step(&run, &steps, (lo, hi), &scope, &mut Seen::default())
        .into_iter()
        .filter(|located| located.hyp.is_none())
        .collect();
    Ok(Some(Ran {
        run,
        steps,
        unexplained,
    }))
}

/// Whether every step of `ops` is checked: `Ok(())` when each unexplained
/// finding is a listed sampled defect, `Err` carrying the first that is not.
fn check(ops: &[Op], codec: SnapshotCodecKind) -> Result<(), String> {
    let Some(ran) = ran(ops, codec, &CodecFacts::of(codec).sampled_bound())? else {
        return Ok(());
    };
    let listed = |located: &Located| {
        SAMPLED_FAILURES
            .iter()
            .any(|entry| (entry.shows)(&ran.run, &ran.steps, located))
    };
    match ran.unexplained.iter().find(|located| !listed(located)) {
        Some(located) => Err(format!(
            "unexplained finding on {ops:?}: {}",
            located.finding.detail
        )),
        None => Ok(()),
    }
}

/// Each listed sampled defect still reproduces on its witness; a fix retires
/// its entry.
#[test]
fn the_listed_sampled_defects_still_reproduce() {
    for entry in &SAMPLED_FAILURES {
        let shown = ran(entry.witness, entry.codec, &PersistenceBound::default())
            .expect("the witness runs to its last step")
            .is_some_and(|ran| {
                ran.unexplained
                    .iter()
                    .any(|located| (entry.shows)(&ran.run, &ran.steps, located))
            });
        assert!(
            shown,
            "defect no longer reproduces: remove {} from SAMPLED_FAILURES ({})",
            entry.ticket, entry.summary
        );
    }
}

fn assert_markdown_witnesses_clean(witnesses: &[&[Step]]) {
    let bound = PersistenceBound::default();
    for steps in witnesses {
        let mut run = Run::on_memory(SnapshotCodecKind::Markdown);
        let (mut lo, mut hi) = (0, run.vfs.trace().len());
        for &step in *steps {
            lo = hi;
            run.apply(step);
            hi = run.vfs.trace().len();
        }
        let scope = Scope {
            codec: SnapshotCodecKind::Markdown,
            disk: Disk::Memory,
            bound: &bound,
            depth: Depth::Fixpoint,
        };
        let unexplained: Vec<_> =
            check_last_step(&run, steps, (lo, hi), &scope, &mut Seen::default())
                .into_iter()
                .filter(|located| located.hyp.is_none())
                .collect();
        assert!(
            unexplained.is_empty(),
            "unexpected findings on {steps:?}: {:?}",
            unexplained
                .iter()
                .map(|l| (&l.finding.persistence, &l.finding.kinds, &l.finding.detail))
                .collect::<Vec<_>>()
        );
    }
}

/// Regression witnesses for the retired Markdown vault checkpoint journal
/// defects (REL8-4131, REL8-4132, REL8-4133, REL8-4134, REL8-4136, REL8-4137):
/// every crash point of the last checkpoint under the full persistence bound —
/// including a second crash at every call inside the recovery open
/// (`Depth::Fixpoint`) — must recover cleanly.
#[test]
fn markdown_vault_checkpoint_crash_witnesses_recover_cleanly() {
    assert_markdown_witnesses_clean(&[
        &[Step::Checkpoint, Step::Checkpoint],
        &[Step::Checkpoint, Step::AppendA, Step::Checkpoint],
        &[Step::Checkpoint, Step::AppendB, Step::Checkpoint],
        &[
            Step::AppendA,
            Step::Checkpoint,
            Step::AppendA,
            Step::Checkpoint,
        ],
        &[Step::AppendA, Step::RotateRelaxed, Step::Checkpoint],
        &[
            Step::AppendA,
            Step::RotateRelaxed,
            Step::AppendA,
            Step::Checkpoint,
        ],
        &[
            Step::Checkpoint,
            Step::AppendA,
            Step::RotateRelaxed,
            Step::Checkpoint,
        ],
    ]);
}

/// The exclusion above lasts only while H1 is listed: once its entry is gone
/// the relaxed rotation has no known defect to compose into an unlistable
/// image, so the sampled tier must draw it again.
#[test]
fn the_relaxed_rotation_is_sampled_once_h1_is_fixed() {
    let h1_listed = EXPECTED_FAILURES.iter().any(|e| e.hypothesis == Hyp::H1);
    let excluded = !sampled_steps().contains(&Step::RotateRelaxed);
    assert!(
        h1_listed || !excluded,
        "H1 is no longer in EXPECTED_FAILURES: draw Step::RotateRelaxed in `sampled_steps` and in `KILLABLE`'s sibling strategies again"
    );
}

proptest! {
    #![proptest_config(config())]

    /// INV-DUR-1 and INV-DUR-3 over sequences of up to 10 transitions with
    /// kills and power cuts, on every codec the build has, the markdown vault included.
    #[test]
    fn inv_dur_sampled_sequences_with_kills_and_cuts_hold(
        ops in prop::collection::vec(op(), 1..=10),
    ) {
        for codec in crate::driver::sampled_codecs() {
            check(&ops, codec).map_err(TestCaseError::fail)?;
        }
    }
}
