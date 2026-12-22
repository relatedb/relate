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
use std::collections::HashMap;

use proptest::prelude::*;
use proptest::test_runner::{Config, RngSeed, TestError, TestRunner};
use relate_storage::SnapshotCodecKind;
use relate_test_support::crash_vfs::{
    crash_image, crash_points, Persistence, PersistenceBound, VfsEvent,
};
use serde_json::Value as Json;

use crate::driver::{check_last_step, Located, Scope, Sweep, TraceWindow};
use crate::facts::CodecFacts;
use crate::oracle::{open_image, Depth, Disk, Seen};
use crate::sampled_defects::{
    after_the_kill, listed, Attributions, Judged, Match, Root, SampledFailure, StateSource,
    SAMPLED_FAILURES,
};
use crate::sut::{codec_state, ImageStop, Run, Step, Stop, CUT_ALPHABET, CUT_POLICY};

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

/// The sequence a sampled run took: its steps, the step index of every
/// checkpoint a kill interrupted past its pin (its restart is the next step)
/// and the op each came from.
struct Trail {
    steps: Vec<Step>,
    fired: Vec<usize>,
    fired_ops: Vec<usize>,
    /// Per fired checkpoint: the store had published no manifest yet when it
    /// began (the kill interrupted the store's first publication).
    fired_on_fresh_store: Vec<bool>,
}

impl Trail {
    /// The judging context of a finding of this sequence.
    fn judged<'a>(
        &'a self,
        codec: SnapshotCodecKind,
        roots: Option<&'a [&'static str]>,
        states: &'a dyn StateSource,
    ) -> Judged<'a> {
        Judged {
            codec,
            steps: &self.steps,
            fired: &self.fired,
            roots,
            fresh: &self.fired_on_fresh_store,
            states,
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
    let mut fired = Vec::new();
    let mut fired_ops = Vec::new();
    let mut fired_on_fresh_store = Vec::new();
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
                // A kill that interrupts the step restarts the process: the
                // sequence holds that restart (it adopts the segment).
                if run.apply_killed(step, after) {
                    if step == Step::Checkpoint && passed_the_pin(&run, start) {
                        fired.push(steps.len() - 1);
                        fired_ops.push(op_index);
                        fired_on_fresh_store.push(fresh);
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
            fired,
            fired_ops,
            fired_on_fresh_store,
        };
        return match stop {
            Stop::StalePin => Ok(None),
            // A cut whose image is itself a listed defect's finding.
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
        trail: Trail {
            steps,
            fired,
            fired_ops,
            fired_on_fresh_store,
        },
        findings,
    }))
}

/// The recovered and the expected state of a state-mismatch finding of
/// `run`, rebuilt in full: the finding's own text cuts both at 220 characters,
/// too short to tell which nodes are missing. Each image is opened once.
struct States<'a> {
    run: &'a Run,
    codec: SnapshotCodecKind,
    memo: RefCell<HashMap<String, Option<(Json, Json)>>>,
}

impl<'a> States<'a> {
    fn new(run: &'a Run, codec: SnapshotCodecKind) -> Self {
        Self {
            run,
            codec,
            memo: RefCell::default(),
        }
    }
}

impl StateSource for States<'_> {
    fn of(&self, located: &Located) -> Option<(Json, Json)> {
        let finding = &located.finding;
        let key = format!(
            "{} {:?} {:?}",
            finding.at, finding.persistence, finding.policy
        );
        self.memo
            .borrow_mut()
            .entry(key)
            .or_insert_with(|| {
                let prefix = finding
                    .detail
                    .strip_prefix("recovered state is not prefix ")?
                    .split_once(':')?
                    .0
                    .parse()
                    .ok()?;
                let trace = self.run.vfs.trace();
                let image =
                    crash_image(&trace, finding.at, &finding.persistence, &finding.policy).ok()?;
                let (graph, _) = open_image(&image, self.codec).ok()?;
                Some((
                    codec_state(self.codec, &graph),
                    codec_state(self.codec, &self.run.model.prefix_graph(prefix)),
                ))
            })
            .clone()
    }
}

/// The tickets whose defect a killed checkpoint of the epoch the sequence
/// ends in shows on its own: each such kill is re-run as the shorter sequence
/// that ends at it, and what its restart shows is judged as a finding of that
/// kill with nothing after it.
fn roots(
    ops: &[Op],
    trail: &Trail,
    codec: SnapshotCodecKind,
    bound: &PersistenceBound,
) -> Vec<&'static str> {
    let epoch = trail.steps.iter().rposition(|step| *step == Step::PowerCut);
    let mut tickets = Vec::new();
    for (kill, op) in trail.fired.iter().zip(&trail.fired_ops) {
        if epoch.is_some_and(|cut| *kill < cut) {
            continue;
        }
        let Ok(Some(shorter)) = ran(&ops[..=*op], codec, bound, &mut Attributions::default())
        else {
            continue;
        };
        let states = States::new(&shorter.run, codec);
        let judged = shorter.trail.judged(codec, None, &states);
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

/// The ticket a power-cut stop belongs to. The stopped run still holds the
/// epoch it stopped in, so the image the cut took is judged as the
/// last-step check of the step before it judges it: a checkpoint kill must
/// have fired in that epoch, every finding of the step must be a listed shape
/// (the check `judge` makes), and one of them must be the cut image itself
/// (the power-loss image at the end of the trace, under the cut's policy).
/// The ticket is that finding's entry. `before` is the trace window of the
/// step before the cut.
fn attributed(
    ops: &[Op],
    run: &Run,
    before_cut: &Trail,
    before: &TraceWindow,
    scope: &Scope<'_>,
) -> Result<&'static str, String> {
    if after_the_kill(&before_cut.steps, &before_cut.fired).is_none() {
        return Err("no checkpoint kill fired in the cut's epoch".to_string());
    }
    // The image a cut takes is the epoch's last crash point, whichever step
    // wrote last (a restart that wrote nothing leaves the point to the step
    // before it).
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
    let states = States::new(run, scope.codec);
    let judged = before_cut.judged(scope.codec, Some(&roots), &states);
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

/// Whether every step of `ops` is checked: `Ok(())` when each finding is a
/// listed sampled defect, `Err` carrying the first that is not (with the
/// remediation, ADR-0966).
fn check(ops: &[Op], codec: SnapshotCodecKind, tally: &mut Attributions) -> Result<(), String> {
    judge(ops, codec, tally, None)
}

/// [`check`], with `injected` judged beside what the run itself found: the
/// one path the proptest takes, so a test that crafts a finding exercises
/// exactly the judging a sampled run gets. A run that stops (an allowed stop
/// or an attributed cut) has no last step to judge, so an injection there is
/// an error, never dropped.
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
    let states = States::new(&ran.run, codec);
    let judged = ran.trail.judged(codec, Some(&roots), &states);
    match findings
        .into_iter()
        .find(|located| listed(&judged, located).is_none())
    {
        Some(located) => Err(format!("{ops:?}: {}", located.report())),
        None => Ok(()),
    }
}

/// Whether `witness` shows `entry` with the alternative `wanted` of a
/// finding's match (the test of one alternative at a time).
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
    let states = States::new(&ran.run, entry.codec);
    let judged = ran.trail.judged(entry.codec, Some(&roots), &states);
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
    let entry = &SAMPLED_FAILURES[0];
    let message = gone(entry, "PowerLoss", entry.losses[0].witness);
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
        Sweep {
            disk: Disk::Memory,
            bound: &PersistenceBound::default(),
            depth: Depth::Fixpoint,
        },
    );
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
