//! Canaries of the sampled tier's model of a killed checkpoint: the kill
//! budget reaches every call of a checkpoint, a publication counts only when
//! its rename ran, and the anchor an open leaves after a journal intent is
//! recorded under the LSN its own bytes name.

use relate_storage::SnapshotCodecKind;
// The Parquet-only canaries below use these; a no-parquet build compiles them out.
#[cfg_attr(not(feature = "parquet"), allow(unused_imports))]
use relate_test_support::crash_vfs::{CrashImage, PersistenceBound, VfsEvent};

#[cfg_attr(not(feature = "parquet"), allow(unused_imports))]
use super::{
    check_last_step, every_manifest_names_its_own_lsn, Attributions, CodecFacts, Depth, Disk, Op,
    Run, Scope, Seen, Step, Sweep, TraceWindow, KILL_BUDGET,
};
#[cfg_attr(not(feature = "parquet"), allow(unused_imports))]
use crate::oracle::Kind;
use crate::sut::kill_image;

/// The mutating calls of a complete checkpoint after `prelude`, and how many
/// of them come before its `checkpoint_begin` marker (the rotation).
pub(super) fn checkpoint_calls(codec: SnapshotCodecKind, prelude: &[Step]) -> (usize, usize) {
    let mut run = Run::on_memory(codec);
    for step in prelude {
        run.apply(*step);
    }
    let begin = run.vfs.trace().len();
    run.apply(Step::Checkpoint);
    let trace = run.vfs.trace();
    let calls = |events: &[VfsEvent]| events.iter().filter(|event| event.is_mutating()).count();
    let marker = trace[begin..]
        .iter()
        .position(|event| matches!(event, VfsEvent::Mark(mark) if mark.tag == "checkpoint_begin"))
        .expect("a checkpoint marks its beginning");
    (calls(&trace[begin..]), calls(&trace[begin..begin + marker]))
}

/// A kill budget below a checkpoint's call count leaves a trace whose last
/// mutating event is inside the checkpoint: every call of the step is
/// reachable as the last one, under every codec, the vault's included.
#[test]
fn a_kill_below_the_checkpoints_call_count_stops_inside_it() {
    for codec in crate::driver::sampled_codecs() {
        let (total, rotation) = checkpoint_calls(codec, &[Step::AppendA]);
        assert!(
            total <= KILL_BUDGET,
            "{codec:?}: {total} calls exceed the kill budget"
        );
        for after in [rotation + 1, (rotation + total) / 2, total - 1] {
            let mut run = Run::on_memory(codec);
            run.apply(Step::AppendA);
            let begin = run.vfs.trace().len();
            assert!(
                run.apply_killed(Step::Checkpoint, after),
                "{codec:?} {after}"
            );
            let open = *run.model.restarts.last().expect("a kill restarts");
            let trace = run.vfs.trace();
            let step = &trace[begin..open];
            assert_eq!(
                step.iter().filter(|event| event.is_mutating()).count(),
                after,
                "{codec:?}: the kill lets exactly {after} calls through"
            );
            let began = step
                .iter()
                .position(
                    |event| matches!(event, VfsEvent::Mark(mark) if mark.tag == "checkpoint_begin"),
                )
                .expect("the kill is after the pin");
            let last = step
                .iter()
                .rposition(|event| event.is_mutating())
                .expect("the step mutated");
            assert!(
                last > began,
                "{codec:?} {after}: the last mutating event is past the begin marker"
            );
            // The last call of a checkpoint is the WAL recycle, after the
            // publication marked itself done.
            let published = step.iter().any(
                |event| matches!(event, VfsEvent::Mark(mark) if mark.tag == "checkpoint_published"),
            );
            assert_eq!(
                published,
                after == total - 1,
                "{codec:?} {after}: only the recycle follows the publication"
            );
        }
    }
}

/// What precedes the checkpoint a Parquet kill interrupts: it replaces a part
/// file, the shape of the listed Parquet defect.
#[cfg(feature = "parquet")]
const PARQUET_PRELUDE: [Step; 3] = [Step::AppendA, Step::Checkpoint, Step::AppendB];

/// The first kill budget of a Parquet checkpoint (after the prelude) that
/// leaves a staged manifest whose rename did not run, the run killed there,
/// and the staged bytes.
#[cfg(feature = "parquet")]
fn parquet_killed_between_a_manifest_stage_and_its_rename() -> (Run, Vec<u8>) {
    let (total, _) = checkpoint_calls(SnapshotCodecKind::Parquet, &PARQUET_PRELUDE);
    for after in 0..total {
        let mut run = Run::on_memory(SnapshotCodecKind::Parquet);
        for step in PARQUET_PRELUDE {
            run.apply(step);
        }
        let begin = run.vfs.trace().len();
        assert!(run.apply_killed(Step::Checkpoint, after));
        let open = *run.model.restarts.last().expect("a kill restarts");
        let step = run.vfs.trace()[begin..open].to_vec();
        let staged: Vec<&String> = step
            .iter()
            .filter_map(|event| match event {
                VfsEvent::Create { path } if path.contains("manifest.json.tmp-") => Some(path),
                _ => None,
            })
            .collect();
        let renamed = crate::sut::renamed_manifests(&step).len();
        if staged.len() > renamed {
            let bytes = crate::sut::staged_bytes(&step, staged[renamed]);
            if !bytes.is_empty() {
                return (run, bytes);
            }
        }
    }
    panic!("no kill budget stops between a manifest stage and its rename");
}

/// Negative control, over-counting: a publication rule that counts a staged
/// manifest write as published (not the rename) makes the oracle accept bytes
/// at the anchor that no rename ever put there. The real rule records only
/// renamed manifests, so the same image is an unexplained manifest.
#[test]
#[cfg(feature = "parquet")]
fn canary_counting_a_staged_manifest_as_published_accepts_a_foreign_anchor() {
    let (run, staged) = parquet_killed_between_a_manifest_stage_and_its_rename();
    let anchor = run.model.facts().anchor();
    assert!(
        run.model
            .manifests
            .iter()
            .all(|(_, bytes, _)| *bytes != staged),
        "the real rule does not record a manifest whose rename did not run"
    );
    let forged = CrashImage::new(kill_image(&run.vfs).iter().map(|(path, bytes)| {
        (
            path.to_string(),
            if path == anchor {
                staged.clone()
            } else {
                bytes.to_vec()
            },
        )
    }));
    let error = run
        .model
        .checkpoint_lsn(&forged)
        .expect_err("a staged manifest is not published");
    assert!(error.contains("no checkpoint published"), "{error}");
    let lsn = crate::sut::manifest_lsn(&staged).expect("a staged manifest names its LSN");
    let mut counted = run.model.clone();
    counted.manifests.push((anchor.to_string(), staged, lsn));
    assert_eq!(
        counted.checkpoint_lsn(&forged),
        Ok(lsn),
        "the mutant accepts it"
    );
}

/// Negative control, under-counting: with the killed checkpoint's renamed
/// manifest left unrecorded, the sampled check goes red on the image the
/// rename left (an unexplained manifest).
#[test]
#[cfg(feature = "parquet")]
fn canary_a_killed_checkpoint_that_records_nothing_is_red() {
    let (total, _) = checkpoint_calls(SnapshotCodecKind::Parquet, &PARQUET_PRELUDE);
    let mut run = Run::on_memory(SnapshotCodecKind::Parquet);
    let mut window = TraceWindow::new(&run);
    for step in PARQUET_PRELUDE {
        run.apply(step);
        window.advance(&run);
    }
    let recorded = run.model.manifests.len();
    assert!(run.apply_killed(Step::Checkpoint, total - 2));
    window.advance(&run);
    assert!(
        run.model.manifests.len() > recorded,
        "the kill after a rename records it"
    );
    let bound = PersistenceBound::default();
    let judge = |run: &Run| {
        let scope = Scope {
            codec: SnapshotCodecKind::Parquet,
            sweep: Sweep {
                disk: Disk::Memory,
                bound: &bound,
                depth: Depth::Recovery,
            },
        };
        let steps = [
            Step::AppendA,
            Step::Checkpoint,
            Step::AppendB,
            Step::Checkpoint,
            Step::Restart,
        ];
        check_last_step(run, &steps, &window, &scope, &mut Seen::default())
    };
    assert!(
        judge(&run)
            .iter()
            .all(|located| !located.finding.kinds.contains(&Kind::UnexplainedManifest)),
        "the recorded publication is explained"
    );
    run.model.manifests.truncate(recorded);
    assert!(
        judge(&run)
            .iter()
            .any(|located| located.finding.kinds.contains(&Kind::UnexplainedManifest)),
        "an unrecorded publication is red"
    );
}

/// What the real recorder does: the anchor under the LSN its own bytes name.
fn record_own_lsn(model: &mut crate::sut::Model, bytes: Vec<u8>, _intent: u64) {
    model.record_opened_anchor(bytes);
}

/// A recorder that trusts the intent: files whatever anchor the open left
/// under the LSN the journal intent named (the pin), the mistake the real one
/// must not make.
fn record_intent_lsn(model: &mut crate::sut::Model, bytes: Vec<u8>, intent: u64) {
    let anchor = model.facts().anchor().to_string();
    model.manifests.push((anchor, bytes, intent));
}

/// The vault run killed in a checkpoint after one append, at the first budget
/// whose recovery open rolls the journal back (the anchor it leaves names a
/// checkpoint older than the intent), recorded through `record`; `None` when
/// no budget of the checkpoint rolls back.
pub(super) fn killed_where_the_open_rolls_back(
    record: fn(&mut crate::sut::Model, Vec<u8>, u64),
) -> Option<(Run, u64)> {
    let codec = SnapshotCodecKind::Markdown;
    let (total, _) = checkpoint_calls(codec, &[Step::AppendA]);
    (0..total).find_map(|after| {
        let mut run = Run::on_memory(codec);
        run.apply(Step::AppendA);
        let recorded = run.model.manifests.len();
        assert!(run.apply_killed_recording(Step::Checkpoint, after, record));
        // The intent the kill left: the partial publication recorded it as a
        // manifest of the pin just before the open's own anchor.
        let (_, _, intent) = run
            .model
            .manifests
            .get(run.model.manifests.len().checked_sub(2)?)?;
        let intent = *intent;
        let anchor = kill_image(&run.vfs)
            .file(run.model.facts().anchor())
            .and_then(crate::sut::manifest_lsn)?;
        (run.model.manifests.len() > recorded && anchor < intent).then_some((run, intent))
    })
}

/// A real recovery open that rolls the journal back leaves the previous
/// manifest, and the model files it under the previous checkpoint's LSN, not
/// the intent's. Driven through `apply_killed` on a real killed checkpoint.
#[test]
fn an_open_that_rolled_back_records_the_old_checkpoint_lsn() {
    let (run, intent) = killed_where_the_open_rolls_back(record_own_lsn)
        .expect("some kill budget of the vault's checkpoint rolls the journal back");
    let (_, bytes, recorded) = run.model.manifests.last().expect("the open's anchor");
    assert!(*recorded < intent, "recorded {recorded}, intent {intent}");
    assert_eq!(crate::sut::manifest_lsn(bytes), Some(*recorded));
    assert!(every_manifest_names_its_own_lsn(&run.model));
}

/// Mutation proof: a recorder that files the anchor under the intent's LSN
/// leaves a manifest recorded under a checkpoint its bytes do not name on a
/// real rolled-back image, which the check above refuses.
#[test]
fn canary_recording_a_rolled_back_anchor_under_the_intent_lsn_is_red() {
    let (run, intent) = killed_where_the_open_rolls_back(record_intent_lsn)
        .expect("the same kill budget rolls back under the mutant");
    let (_, bytes, recorded) = run.model.manifests.last().expect("the open's anchor");
    assert_eq!(*recorded, intent);
    assert_ne!(crate::sut::manifest_lsn(bytes), Some(intent));
    assert!(
        !every_manifest_names_its_own_lsn(&run.model),
        "the mutant's recording is caught"
    );
}

/// Every kill budget of the vault's checkpoint runs clean through the tier's
/// own checks, the invariant that each recorded manifest is filed under the LSN
/// its bytes name included: a recorder that files the rolled-back anchor under
/// the intent's LSN is red here, in `ran`, not only in a canary.
#[test]
fn every_kill_budget_of_the_vaults_checkpoint_is_judged_through_the_tier() {
    let codec = SnapshotCodecKind::Markdown;
    let (total, _) = checkpoint_calls(codec, &[Step::AppendA]);
    for after in 0..total {
        let ops = [
            Op::Plain(Step::AppendA),
            Op::Killed(Step::Checkpoint, after),
        ];
        // The unlisted findings of a budget are the listed defect's; the
        // manifest invariant is `ran`'s own error.
        let bound = CodecFacts::of(codec).sampled_bound();
        super::ran(&ops, codec, &bound, &mut Attributions::default())
            .unwrap_or_else(|why| panic!("{after}: {why}"));
    }
    assert!(
        killed_where_the_open_rolls_back(record_own_lsn).is_some(),
        "some budget of the sweep rolls the journal back"
    );
}
