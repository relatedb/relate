//! The sampled tier (ADR-0985): sequences too long to enumerate, drawn by
//! `proptest` from a seeded stream, over the cut alphabet plus a *kill* inside
//! a step, a checkpoint's publication included. A kill stops the process after
//! a drawn number of mutating calls, restarts it on what it left in the trace
//! (`CrashVfs::revive`), and goes on; a power cut continues on the pessimistic
//! image. After the last step every crash point of that step is judged by the
//! same oracle as the exhaustive tiers: every finding is a failure unless it
//! is a listed sampled defect (`SAMPLED_FAILURES`, strict signatures that only
//! shrink).
//!
//! Deterministic: the seed is fixed unless `PROPTEST_RNG_SEED` is set (the
//! nightly job sets it per run), no clock is read, and the store is memory-backed.

use std::cell::RefCell;

use proptest::prelude::*;
use proptest::test_runner::{Config, RngSeed, TestError, TestRunner};
use relate_storage::SnapshotCodecKind;
use relate_test_support::crash_vfs::{crash_points, Persistence, PersistenceBound, VfsEvent};

use crate::driver::{check_last_step, Located, Scope, Sweep, TraceWindow};
use crate::facts::CodecFacts;
use crate::oracle::{Depth, Disk, Seen};
use crate::sampled_defects::{
    after_the_kill, listed, Attributions, Judged, Kill, Match, Root, SampledFailure,
    SAMPLED_FAILURES,
};
use crate::sut::{ImageStop, Run, Step, Stop, CUT_ALPHABET, CUT_POLICY};

#[path = "sampled_canaries.rs"]
mod canaries;
#[path = "sampled_controls.rs"]
mod controls;

/// The seed every pull-request run draws from.
const PINNED_SEED: u64 = 0x5a_3b1ed;

/// The steps a kill can interrupt: every step that writes. A killed
/// checkpoint leaves the model the publications its trace shows (a manifest
/// whose rename ran, a journal intent); a restart or a cut writes nothing a
/// kill could cut short.
const KILLABLE: [Step; 6] = [
    Step::AppendA,
    Step::AppendB,
    Step::Sync,
    Step::Rotate,
    Step::RotateRelaxed,
    Step::Checkpoint,
];

/// The most mutating calls a kill is drawn to let through: past the longest
/// step (the vault's checkpoint makes about 45), so every call of every step
/// can be the last one; a budget a step does not use up leaves it complete.
const KILL_BUDGET: usize = 56;

/// One transition of a sampled sequence.
#[derive(Clone, Copy, Debug)]
pub enum Op {
    /// A step that runs to completion.
    Plain(Step),
    /// A killable step, the process dying after this many mutating calls (a
    /// budget the step may not use up, in which case it completes).
    Killed(Step, usize),
}

impl Op {
    pub fn step(self) -> Step {
        match self {
            Op::Plain(step) | Op::Killed(step, _) => step,
        }
    }
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        5 => prop::sample::select(CUT_ALPHABET).prop_map(Op::Plain),
        3 => (prop::sample::select(&KILLABLE[..]), 0usize..KILL_BUDGET)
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

/// Whether a killed checkpoint got past its pin: its trace holds the
/// `checkpoint_begin` marker. A kill in the rotation before the pin leaves the
/// store with nothing published and nothing journaled (the kill is a killed
/// rotation, which the other killable steps already cover), so it is no
/// killed checkpoint of the epoch.
fn passed_the_pin(run: &Run, step_start: usize) -> bool {
    run.vfs.trace()[step_start..]
        .iter()
        .any(|event| matches!(event, VfsEvent::Mark(mark) if mark.tag == "checkpoint_begin"))
}

/// Whether every manifest the model recorded is filed under the LSN its own
/// bytes name. Checked after every step of every sampled run, so a recorder
/// that trusts a journal intent over the anchor it opened is red in the
/// ordinary sampled tests, not only in a canary.
fn every_manifest_names_its_own_lsn(model: &crate::sut::Model) -> bool {
    model
        .manifests
        .iter()
        .all(|(_, bytes, lsn)| crate::sut::manifest_lsn(bytes) == Some(*lsn))
}

/// What a sampled sequence left: the run, the sequence it took and the
/// findings of its last step.
struct Ran {
    run: Run,
    trail: Trail,
    findings: Vec<Located>,
}

struct Trail {
    steps: Vec<Step>,
    kills: Vec<Kill>,
}

impl Trail {
    fn judged<'a>(
        &'a self,
        codec: SnapshotCodecKind,
        roots: Option<&'a [&'static str]>,
    ) -> Judged<'a> {
        Judged {
            codec,
            steps: &self.steps,
            kills: &self.kills,
            roots,
        }
    }
}

/// Run `ops`. `Ok(None)` when the run ends where the model cannot judge it
/// and the stop is an allowed one; `Err` for any other stop. A power cut
/// whose image recovers elsewhere after a killed checkpoint is allowed only
/// when the image is itself a listed finding, and is counted in `tally`.
fn ran(
    ops: &[Op],
    codec: SnapshotCodecKind,
    bound: &PersistenceBound,
    tally: &mut Attributions,
) -> Result<Option<Ran>, String> {
    let mut run = Run::on_memory(codec);
    let mut steps = Vec::new();
    let mut kills = Vec::new();
    let mut window = TraceWindow::new(&run);
    let mut before = window.clone();
    for (op_index, op) in ops.iter().enumerate() {
        before = window.clone();
        let start = run.vfs.trace().len();
        let fresh = run.model.manifests.is_empty();
        steps.push(op.step());
        match *op {
            Op::Plain(step) => run.apply(step),
            Op::Killed(step, after) => {
                if run.apply_killed(step, after) {
                    if step == Step::Checkpoint && passed_the_pin(&run, start) {
                        kills.push(Kill {
                            step: steps.len() - 1,
                            op: op_index,
                            fresh_store: fresh,
                        });
                    }
                    steps.push(Step::Restart);
                }
            }
        }
        if !every_manifest_names_its_own_lsn(&run.model) {
            return Err(format!(
                "a recorded manifest is filed under an LSN its bytes do not name after {op:?} in {ops:?}"
            ));
        }
        if run.stopped().is_some() {
            break;
        }
        window.advance(&run);
    }
    let scope = Scope {
        codec,
        sweep: Sweep {
            disk: Disk::Memory,
            bound,
            depth: Depth::Recovery,
        },
    };
    if let Some(stop) = run.stopped() {
        let cut = steps.len() - 1;
        let trail = Trail {
            steps: steps[..cut].to_vec(),
            kills,
        };
        return match stop {
            Stop::StalePin => Ok(None),
            Stop::Cut(ImageStop::RecoveredElsewhere | ImageStop::OpenFailed) => {
                match attributed(ops, &run, &trail, &before, &scope) {
                    Ok(ticket) => {
                        tally.record(ticket);
                        Ok(None)
                    }
                    Err(why) => Err(format!("stopped at {stop:?}: {ops:?}: {why}")),
                }
            }
            other => Err(format!("stopped at {other:?}: {ops:?}")),
        };
    }
    let findings = check_last_step(&run, &steps, &window, &scope, &mut Seen::default());
    Ok(Some(Ran {
        run,
        trail: Trail { steps, kills },
        findings,
    }))
}

fn roots(
    ops: &[Op],
    trail: &Trail,
    codec: SnapshotCodecKind,
    bound: &PersistenceBound,
) -> Vec<&'static str> {
    let epoch = trail.steps.iter().rposition(|step| *step == Step::PowerCut);
    let mut tickets = Vec::new();
    for kill in &trail.kills {
        if epoch.is_some_and(|cut| kill.step < cut) {
            continue;
        }
        let Ok(Some(shorter)) = ran(&ops[..=kill.op], codec, bound, &mut Attributions::default())
        else {
            continue;
        };
        let judged = shorter.trail.judged(codec, None);
        tickets.extend(
            shorter
                .findings
                .iter()
                .filter_map(|located| listed(&judged, located))
                .map(|entry| entry.ticket),
        );
    }
    tickets.sort_unstable();
    tickets.dedup();
    tickets
}

fn attributed(
    ops: &[Op],
    run: &Run,
    before_cut: &Trail,
    before: &TraceWindow,
    scope: &Scope<'_>,
) -> Result<&'static str, String> {
    if after_the_kill(&before_cut.steps, &before_cut.kills).is_none() {
        return Err("no checkpoint kill fired in the cut's epoch".to_string());
    }
    let trace = run.vfs.trace();
    let last = crash_points(&trace)
        .last()
        .expect("a crash point 0 always exists");
    let found = check_last_step(
        run,
        &before_cut.steps,
        &before.reaching(last),
        scope,
        &mut Seen::default(),
    );
    let roots = roots(ops, before_cut, scope.codec, scope.sweep.bound);
    let judged = before_cut.judged(scope.codec, Some(&roots));
    if let Some(unlisted) = found.iter().find(|l| listed(&judged, l).is_none()) {
        return Err(format!(
            "an unlisted finding on the step before the cut: {}",
            unlisted.finding.detail
        ));
    }
    found
        .iter()
        .find(|l| {
            l.finding.at == last
                && l.finding.persistence == Persistence::PowerLoss
                && l.finding.policy == CUT_POLICY
        })
        .and_then(|l| listed(&judged, l))
        .map(|entry| entry.ticket)
        .ok_or_else(|| "the cut image itself shows no listed finding".to_string())
}

fn check(ops: &[Op], codec: SnapshotCodecKind, tally: &mut Attributions) -> Result<(), String> {
    judge(ops, codec, tally, None)
}

fn judge(
    ops: &[Op],
    codec: SnapshotCodecKind,
    tally: &mut Attributions,
    injected: Option<Located>,
) -> Result<(), String> {
    let bound = CodecFacts::of(codec).sampled_bound();
    let Some(ran) = ran(ops, codec, &bound, tally)? else {
        return match injected {
            None => Ok(()),
            Some(_) => Err(format!("{ops:?} stopped: nothing to inject a finding into")),
        };
    };
    let findings: Vec<&Located> = ran.findings.iter().chain(injected.as_ref()).collect();
    if findings.is_empty() {
        return Ok(());
    }
    let roots = roots(ops, &ran.trail, codec, &bound);
    let judged = ran.trail.judged(codec, Some(&roots));
    match findings
        .into_iter()
        .find(|located| listed(&judged, located).is_none())
    {
        Some(located) => Err(format!("{ops:?}: {}", located.report())),
        None => Ok(()),
    }
}

fn witness_shows(
    entry: &SampledFailure,
    witness: &[Op],
    wanted: impl Fn(&Match<'_>) -> bool,
) -> bool {
    let bound = CodecFacts::of(entry.codec).sampled_bound();
    let Some(ran) = ran(witness, entry.codec, &bound, &mut Attributions::default())
        .expect("the witness runs to its last step")
    else {
        return false;
    };
    let roots = roots(witness, &ran.trail, entry.codec, &bound);
    let judged = ran.trail.judged(entry.codec, Some(&roots));
    ran.findings.iter().any(|located| {
        entry
            .matches(&judged, located)
            .is_some_and(|found| wanted(&found))
    })
}

/// What a listed defect that no longer reproduces tells the reader: the
/// defect was fixed, so its entry goes (ADR-0966).
const STALE_FIX: &str = "\nWhy it is a rule: ADR-0966: a listed sampled defect that stops reproducing was fixed, and the list only shrinks.\nHow to fix: delete the entry (or the alternative) named above from SAMPLED_FAILURES, with its witnesses; never add an entry to pass.\nEscalate when: the witness stops reproducing but the defect is not fixed (the sampled model changed): ask the human driver before editing the signature.\nAll gates: docs/testing/verification-gates.md";

/// The message of a listed alternative that no longer reproduces.
fn gone(entry: &SampledFailure, what: &str, witness: &[Op]) -> String {
    format!(
        "{what} no longer reproduces on {witness:?}: remove it from {} in SAMPLED_FAILURES ({}){STALE_FIX}",
        entry.ticket, entry.summary
    )
}

/// Every alternative of every listed sampled defect (each persistence class,
/// each text, each following step) still reproduces on its own witness: a
/// signature carries no alternative nobody reproduced, and a fix retires its
/// entry or alternative.
#[test]
fn the_listed_sampled_defects_still_reproduce() {
    for entry in &SAMPLED_FAILURES {
        // A codec this build does not compile has no witness to replay (the
        // exhaustive tiers filter the same way, `driver::codecs`).
        if !entry.codec.is_compiled() {
            continue;
        }
        for alt in entry.losses {
            assert!(
                witness_shows(entry, alt.witness, |found| found.loss == alt.value),
                "{}",
                gone(entry, &format!("{:?}", alt.value), alt.witness)
            );
        }
        for alt in entry.texts {
            assert!(
                witness_shows(entry, alt.witness, |found| found.text == alt.value),
                "{}",
                gone(entry, &format!("{:?}", alt.value), alt.witness)
            );
        }
        if let Root::FreshStore(positions) = entry.root {
            for alt in positions {
                assert!(
                    witness_shows(entry, alt.witness, |found| found.fresh == Some(alt.value)),
                    "{}",
                    gone(
                        entry,
                        &format!("a fresh-store kill, {:?}", alt.value),
                        alt.witness
                    )
                );
            }
        }
        for alt in entry.later {
            assert!(
                witness_shows(entry, alt.witness, |found| found.after.contains(&alt.value)),
                "{}",
                gone(
                    entry,
                    &format!("a finding after {:?}", alt.value),
                    alt.witness
                )
            );
        }
    }
}

/// The stale-entry message ends with the remediation block, like every red
/// run of the tier.
#[test]
fn the_stale_entry_message_ends_with_the_remediation() {
    use crate::oracle::Kind;
    use crate::sampled_defects::{Alt, Loss, Text};

    let entry = SampledFailure {
        ticket: "REL8-0000",
        summary: "synthetic defect",
        codec: SnapshotCodecKind::Parquet,
        kinds: &[Kind::OpenFailed],
        root: Root::Kill,
        losses: &[Alt {
            value: Loss::PowerLoss,
            witness: &[Op::Plain(Step::AppendA)],
        }],
        texts: &[Alt {
            value: Text::MissingNodesPart,
            witness: &[Op::Plain(Step::AppendA)],
        }],
        later: &[],
    };
    let message = gone(&entry, "PowerLoss", entry.losses[0].witness);
    for part in ["Why it is a rule:", "How to fix:", "Escalate when:"] {
        assert!(message.contains(part), "{message}");
    }
    assert!(message.contains(entry.ticket), "{message}");
}

/// Regression witnesses for the retired Markdown vault checkpoint journal
/// defects (REL8-4131, REL8-4132, REL8-4133, REL8-4134, REL8-4136, REL8-4137):
/// every crash point of the last checkpoint under the full persistence bound —
/// including a second crash at every call inside the recovery open
/// (`Depth::Fixpoint`) — must recover cleanly.
#[test]
fn markdown_vault_checkpoint_crash_witnesses_recover_cleanly() {
    for codec in crate::driver::folder_codecs() {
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
            codec,
            Sweep {
                disk: Disk::Memory,
                bound: &PersistenceBound::default(),
                depth: Depth::Fixpoint,
            },
        );
    }
}

/// INV-DUR-1 and INV-DUR-3 over sequences of up to 10 transitions with kills
/// and power cuts, on every codec the build has, the markdown vault included.
/// The power-cut stops attributed to a listed defect are counted per ticket
/// and printed at the end of the run.
#[test]
fn inv_dur_sampled_sequences_with_kills_and_cuts_hold() {
    let mut runner = TestRunner::new(config());
    let tally = RefCell::new(Attributions::default());
    let result = runner.run(&prop::collection::vec(op(), 1..=10), |ops| {
        for codec in crate::driver::sampled_codecs() {
            check(&ops, codec, &mut tally.borrow_mut()).map_err(TestCaseError::fail)?;
        }
        Ok(())
    });
    eprintln!("{}", tally.borrow().report());
    if let Err(error) = result {
        match error {
            TestError::Fail(reason, ops) => panic!("{reason}\nminimal failing input: {ops:?}"),
            TestError::Abort(reason) => panic!("{reason}"),
        }
    }
}
