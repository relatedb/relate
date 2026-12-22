//! The defects this model has found and not yet seen fixed, by strict
//! signature (ADR-0985 decision 6): the check that failed, where the judged
//! state came from, the modes it appears in, and the steps without which the
//! sequence cannot cause it. The list may only shrink: a finding no entry
//! explains fails the run, and an entry whose witnesses stop reproducing
//! fails too. This is a second copy of the storage crash model's list shape
//! on purpose: that crate's explainer is bound to its own model.

use super::oracle::{Check, Source, Violation};
use super::{Mode, Step};

/// One confirmed defect awaiting its tracking record.
pub struct DbExpectedFailure {
    /// The tracking record.
    pub ticket: &'static str,
    pub summary: &'static str,
    /// The modes the defect shows in.
    pub modes: &'static [Mode],
    /// The check it fails, and where the judged state came from.
    pub check: Check,
    pub sources: &'static [Source],
    /// Whether the sequence holds the steps the defect needs.
    pub enabled_by: fn(&[Step]) -> bool,
    /// The shortest sequences found that show it; each must keep doing so.
    pub witnesses: &'static [(Mode, &'static [Step])],
    /// Modes whose witness is `[Commit, KillInCheckpoint, Commit]` with the
    /// kill landing right after the checkpoint's first manifest rename. The
    /// call count of that point depends on the snapshot codec the build has,
    /// so it is read from a measured checkpoint, never written as a literal.
    pub rename_witnesses: &'static [Mode],
    /// Whether the defect lives in the Parquet snapshot codec's multi-file
    /// publication (parts, then the manifest). A build without the codec
    /// publishes one `graph.json` by atomic rename and must NOT show it:
    /// the witness is then asserted clean, so neither build skips the check.
    pub parquet_only: bool,
}

impl DbExpectedFailure {
    /// Every witness of this defect: the literal step tables and the ones
    /// derived from the measured manifest-rename call count.
    fn all_witnesses(&self) -> Vec<(Mode, Vec<Step>)> {
        let derived = self.rename_witnesses.iter().map(|mode| {
            let after = super::first_manifest_rename_calls(*mode);
            (
                *mode,
                vec![Step::Commit, Step::KillInCheckpoint { after }, Step::Commit],
            )
        });
        let literal = self
            .witnesses
            .iter()
            .map(|(mode, steps)| (*mode, steps.to_vec()));
        literal.chain(derived).collect()
    }

    /// Whether this defect applies to the build's snapshot codec: a
    /// Parquet-only defect cannot show without the codec.
    fn applicable(&self) -> bool {
        !self.parquet_only || cfg!(feature = "parquet")
    }

    /// Whether `violation`, found by `steps` in `mode`, is this defect.
    pub fn explains(&self, mode: Mode, steps: &[Step], violation: &Violation) -> bool {
        self.modes.contains(&mode)
            && self.applicable()
            && self.check == violation.check
            && self.sources.contains(&violation.source)
            && (self.enabled_by)(steps)
    }
}

fn is_write(step: &Step) -> bool {
    matches!(step, Step::Commit | Step::CommitBatch(_) | Step::Checkpoint)
}

/// Whether a step satisfying `first` is followed by a commit or a checkpoint.
fn then_writes(steps: &[Step], first: fn(&Step) -> bool) -> bool {
    steps
        .iter()
        .position(first)
        .is_some_and(|at| steps[at + 1..].iter().any(is_write))
}

fn checkpoint_kill(step: &Step) -> bool {
    matches!(step, Step::KillInCheckpoint { .. })
}

fn kill(step: &Step) -> bool {
    matches!(
        step,
        Step::KillInCommit { .. } | Step::KillInCheckpoint { .. }
    )
}

/// The confirmed defects. The list may only shrink.
pub const DB_EXPECTED_FAILURES: [DbExpectedFailure; 2] = [
    DbExpectedFailure {
        ticket: "REL8-4150",
        summary: "a store on a non-durable VFS recycles the WAL segment a recovery left closed without a dump, \
                  so the next commit after a killed commit or checkpoint loses an acknowledged row on a plain reopen",
        modes: &[Mode::Memory],
        check: Check::NotPrefix,
        sources: &[Source::Restart, Source::Kill, Source::LastStep],
        enabled_by: |steps| then_writes(steps, kill),
        witnesses: &[
            (
                Mode::Memory,
                &[
                    Step::Commit,
                    Step::KillInCommit { after: 1 },
                    Step::Commit,
                    Step::Restart,
                ],
            ),
            (
                Mode::Memory,
                &[
                    Step::Commit,
                    Step::KillInCheckpoint { after: 1 },
                    Step::Commit,
                    Step::Restart,
                ],
            ),
        ],
        rename_witnesses: &[],
        parquet_only: false,
    },
    DbExpectedFailure {
        ticket: "REL8-4151",
        summary: "a checkpoint killed between its manifest rename and the directory sync leaves a rename the next \
                  process treats as durable: the following checkpoint publishes parts before the manifest entry is \
                  durable, so a power cut that keeps the part but not the rename leaves a store that refuses to open",
        modes: &[Mode::Full, Mode::EverySecond, Mode::Snapshot],
        check: Check::OpenFailed,
        sources: &[Source::LastStep],
        enabled_by: |steps| then_writes(steps, checkpoint_kill),
        witnesses: &[],
        rename_witnesses: &[Mode::Snapshot, Mode::Full],
        parquet_only: true,
    },
];

/// The retired reopen-barrier defect (REL8-3886): the two witnesses that
/// showed it — a killed commit or a relaxed-mode restart followed by a
/// checkpoint and a commit — recover the whole prefix now that a reopen
/// adopts the segment unsynced and a barrier covers every earlier unsynced
/// segment first.
#[test]
fn the_retired_reopen_barrier_witnesses_run_clean() {
    for (mode, steps) in [
        (
            Mode::Full,
            &[
                Step::KillInCommit { after: 3 },
                Step::KillInCheckpoint { after: 2 },
                Step::Commit,
            ][..],
        ),
        (
            Mode::EverySecond,
            &[
                Step::Commit,
                Step::Restart,
                Step::KillInCheckpoint { after: 2 },
                Step::Commit,
            ][..],
        ),
    ] {
        if let Err(violation) = super::run_deep(mode, steps) {
            panic!("{mode:?} {}: {}", super::literal(steps), violation.detail);
        }
    }
}

/// Each listed defect still reproduces on its witnesses; a fix retires its
/// entry.
#[test]
fn the_listed_db_defects_still_reproduce() {
    for entry in &DB_EXPECTED_FAILURES {
        for (mode, steps) in entry.all_witnesses() {
            let steps = &steps[..];
            let found = super::run_deep(mode, steps).err();
            if !entry.applicable() {
                assert!(
                    found.is_none(),
                    "{} is a Parquet-codec defect but shows without the codec on {mode:?} {}: {:?}",
                    entry.ticket,
                    super::literal(steps),
                    found.map(|v| v.detail)
                );
                continue;
            }
            let shown = found.is_some_and(|violation| entry.explains(mode, steps, &violation));
            assert!(
                shown,
                "defect no longer reproduces on {mode:?} {}: remove {} from DB_EXPECTED_FAILURES ({})",
                super::literal(steps),
                entry.ticket,
                entry.summary
            );
        }
    }
}
