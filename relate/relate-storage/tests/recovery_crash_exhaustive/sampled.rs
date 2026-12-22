//! The sampled tier (ADR-0985): sequences too long to enumerate, drawn by
//! `proptest` from a seeded stream, over the cut alphabet plus a *kill* inside
//! a step. A kill stops the process after a drawn number of mutating calls,
//! restarts it on what it left in the trace (`CrashVfs::revive`), and goes on;
//! a power cut continues on the pessimistic image. After the last step every
//! crash point of that step is judged by the same oracle as the exhaustive
//! tiers: every finding is a failure (the confirmed-defect list is empty).
//!
//! Deterministic: the seed is fixed unless `PROPTEST_RNG_SEED` is set (the
//! nightly job sets it per run), no clock is read, and the store is memory-backed.

use proptest::prelude::*;
use proptest::test_runner::{Config, RngSeed};
use relate_storage::SnapshotCodecKind;
use relate_test_support::crash_vfs::PersistenceBound;

use crate::driver::{check_last_step, Located, Scope, TraceWindow};
use crate::facts::CodecFacts;
use crate::oracle::{Depth, Disk, Seen};
use crate::sut::{Run, Step, CUT_ALPHABET};

/// The seed every pull-request run draws from.
const PINNED_SEED: u64 = 0x5a_3b1ed;

/// The steps a kill can interrupt: a checkpoint's publication is not killed
/// mid-way (the model would have to record a half-published manifest), and a
/// restart or a cut is not a step that writes.
const KILLABLE: [Step; 5] = [
    Step::AppendA,
    Step::AppendB,
    Step::Sync,
    Step::Rotate,
    Step::RotateRelaxed,
];

/// One transition of a sampled sequence.
#[derive(Clone, Copy, Debug)]
enum Op {
    /// A step that runs to completion.
    Plain(Step),
    /// A killable step, the process dying after this many mutating calls (a
    /// budget the step may not use up, in which case it completes).
    Killed(Step, usize),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        5 => prop::sample::select(CUT_ALPHABET).prop_map(Op::Plain),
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

/// What a sampled sequence ended with.
enum Sampled {
    /// Every check ran and held.
    Clean,
    /// The run stopped where the model cannot judge it, on an allowed stop:
    /// nothing was checked.
    Stopped,
    /// The first finding the last step produced.
    Findings(Located),
}

/// Run `ops`. `Err` for a stop that is not allowed.
fn ran(ops: &[Op], codec: SnapshotCodecKind, bound: &PersistenceBound) -> Result<Sampled, String> {
    let mut run = Run::on_memory(codec);
    let mut steps = Vec::new();
    let mut window = TraceWindow::new(&run);
    for op in ops {
        match *op {
            Op::Plain(step) => {
                steps.push(step);
                run.apply(step);
            }
            Op::Killed(step, after) => {
                steps.push(step);
                // A kill that interrupts the step restarts the process: the
                // sequence holds that restart (it adopts the segment).
                if run.apply_killed(step, after) {
                    steps.push(Step::Restart);
                }
            }
        }
        window.advance(&run);
    }
    if let Some(stop) = run.stopped() {
        return if stop.is_allowed() {
            Ok(Sampled::Stopped)
        } else {
            Err(format!("stopped at {stop:?}: {ops:?}"))
        };
    }
    let scope = Scope {
        codec,
        sweep: crate::driver::Sweep {
            disk: Disk::Memory,
            bound,
            depth: Depth::Recovery,
        },
    };
    let findings = check_last_step(&run, &steps, &window, &scope, &mut Seen::default());
    Ok(match findings.into_iter().next() {
        Some(first) => Sampled::Findings(first),
        None => Sampled::Clean,
    })
}

/// Whether every step of `ops` is checked: `Ok(())` when the run was checked
/// and held, or stopped on an allowed stop; `Err` carrying the first finding
/// or the disallowed stop.
fn check(ops: &[Op], codec: SnapshotCodecKind) -> Result<(), String> {
    match ran(ops, codec, &CodecFacts::of(codec).sampled_bound())? {
        Sampled::Clean | Sampled::Stopped => Ok(()),
        Sampled::Findings(first) => Err(format!("{ops:?}: {}", first.report())),
    }
}

/// Regression witnesses for the retired Markdown vault checkpoint journal
/// defects (REL8-4131, REL8-4132, REL8-4133, REL8-4134, REL8-4136, REL8-4137):
/// every crash point of the last checkpoint under the full persistence bound —
/// including a second crash at every call inside the recovery open
/// (`Depth::Fixpoint`) — must recover cleanly.
#[test]
fn markdown_vault_checkpoint_crash_witnesses_recover_cleanly() {
    crate::driver::assert_witnesses_clean(
        &[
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
        ],
        SnapshotCodecKind::Markdown,
        crate::driver::Sweep {
            disk: Disk::Memory,
            bound: &PersistenceBound::default(),
            depth: Depth::Fixpoint,
        },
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
