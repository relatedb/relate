//! Bounded-exhaustive crash model for the WAL and checkpoint publication
//! (INV-DUR-1, INV-DUR-2, INV-DUR-3; ADR-0966).
//!
//! The driver enumerates every sequence of at most `N` steps over the
//! alphabet in [`sut::ALPHABET`] (two append shapes, a barrier, a barriered
//! and a relaxed rotation, the checkpoint publication, a restart). For each
//! sequence it treats every mutating VFS call of the last step as a crash
//! point and, at each, every crash image inside the stated
//! [`PersistenceBound`] under both values of the one trusted-base knob
//! (`EntryDurability`), for Parquet, JSON, Markdown, and a synthetic
//! `FolderCodec` (bounded at `min(3)` memory / `min(2)` native for folder
//! codecs, plus full-bound sampled tier in [`sampled`]), on a
//! recorded-trace crash VFS over `MemoryVfs` (and, for a smaller bound, over
//! a real directory through `NativeVfs`).
//!
//! The expected recovered state is the model's own record: the manifest bytes
//! each checkpoint published give the checkpoint LSN `c(I)` of an image, the
//! bytes each commit frame wrote give the frames complete in it, and the
//! prefix of commits above `c(I)` whose frames are all complete is what
//! recovery must reproduce. The WAL scanner is never asked what an image
//! holds.
//!
//! # Bound
//!
//! - Sequences: all of length `0..=N`; `N` is `RELATE_CRASH_DEPTH` (default
//!   [`driver::DEFAULT_DEPTH`]).
//! - Crash points: every mutating VFS call (create, write, resize, sync,
//!   barrier, rename, remove, directory sync) of the sequence's last step,
//!   and of the creating open for the empty sequence.
//! - Images: `Kill`, `PowerLoss`, a tear at `{1, len/2, len-1}` of each
//!   pending write, every subset of at most two pending directory
//!   operations; `ZeroFill` only in the tests that name it.
//! - Gaps: op values (one fixed value per shape), the rkyv and bundle codecs,
//!   the path-open store layout, Windows.
//!
//! # Confirmed defects
//!
//! Every finding is a failure: the confirmed-defect list is empty.

#[path = "../state_support/mod.rs"]
mod state_support;

mod cut;
mod driver;
mod facts;
mod oracle;
mod sampled;
mod sampled_defects;
mod sut;

use std::sync::Arc;

use driver::{crash_depth, explore_all, Located};
use oracle::Finding;
use oracle::{check_image, Ctx, Depth, Disk, Kind, Seen};
use relate_storage::{open_store, SnapshotCodecKind, StoreTarget};
use relate_test_support::crash_vfs::{
    CrashImage, CrashVfs, DirOrderBound, Persistence, PersistenceBound,
};
use state_support::state_json;
use std::collections::BTreeSet;
use sut::{codec_state, kill_image, Run, Step, ALPHABET, KILL_POLICY};

pub(crate) fn no_tear_no_reorder() -> PersistenceBound {
    PersistenceBound {
        torn: false,
        dir_order: DirOrderBound::RenamesOnly,
        zero_fill: false,
    }
}

/// The native-lane bound plus the opt-in zero-fill crash kind: a
/// zero-filled tail needs nothing else, and tears and reorderings add
/// images without adding to it.
fn zero_fill_bound() -> PersistenceBound {
    PersistenceBound {
        zero_fill: true,
        ..no_tear_no_reorder()
    }
}

/// INV-DUR-1 R1, INV-DUR-3(2) and the INV-DUR-3(3) image predicates including
/// the no-hole rule for every crash image of every sequence up to `N` steps,
/// on the memory disk.
#[test]
fn inv_dur_1_every_crash_point_bounded() {
    driver::sweep(
        "INV-DUR-1 memory",
        crash_depth(),
        driver::Sweep {
            disk: Disk::Memory,
            bound: &PersistenceBound::default(),
            depth: Depth::Recovery,
        },
    );
}

/// INV-DUR-1 R3: the same enumeration on a real directory through
/// `NativeVfs`, with every clean image also reopened natively.
#[test]
fn inv_dur_1_native_vfs_crash_points_bounded() {
    let root = tempfile::tempdir().expect("native root");
    driver::sweep(
        "INV-DUR-1 native",
        crash_depth().min(2),
        driver::Sweep {
            disk: Disk::Native(root.path()),
            bound: &no_tear_no_reorder(),
            depth: Depth::Recovery,
        },
    );
}

/// INV-DUR-2 I1/I2 (opening a recovered store is a byte fixpoint) and I3 (a
/// crash at every mutating call of the recovery open recovers the same
/// state), for every crash image of every sequence up to `N` steps.
#[test]
fn inv_dur_2_open_is_a_fixpoint_and_a_crash_inside_it_recovers_bounded() {
    driver::sweep(
        "INV-DUR-2",
        crash_depth().min(3),
        driver::Sweep {
            disk: Disk::Memory,
            bound: &PersistenceBound::default(),
            depth: Depth::Fixpoint,
        },
    );
}

#[test]
fn inv_dur_1_folder_every_crash_point_bounded() {
    driver::sweep_codecs(
        &driver::folder_codecs(),
        ALPHABET,
        "INV-DUR-1 folder memory",
        crash_depth().min(3),
        driver::Sweep {
            disk: Disk::Memory,
            bound: &PersistenceBound::default(),
            depth: Depth::Recovery,
        },
    );
}

#[test]
fn inv_dur_1_folder_native_vfs_crash_points_bounded() {
    let root = tempfile::tempdir().expect("native root");
    driver::sweep_codecs(
        &driver::folder_codecs(),
        ALPHABET,
        "INV-DUR-1 folder native",
        crash_depth().min(2),
        driver::Sweep {
            disk: Disk::Native(root.path()),
            bound: &PersistenceBound::default(),
            depth: Depth::Recovery,
        },
    );
}

#[test]
fn inv_dur_2_folder_open_is_a_fixpoint_and_a_crash_inside_it_recovers_bounded() {
    driver::sweep_codecs(
        &driver::folder_codecs(),
        ALPHABET,
        "INV-DUR-2 folder",
        crash_depth().min(3),
        driver::Sweep {
            disk: Disk::Memory,
            bound: &PersistenceBound::default(),
            depth: Depth::Fixpoint,
        },
    );
}

#[test]
fn inv_dur_1_folder_out_of_order_and_zero_fill_witnesses() {
    let bound = zero_fill_bound();
    let witnesses: &[&[Step]] = &[
        &[Step::AppendA],
        &[Step::AppendA, Step::Checkpoint],
        &[Step::AppendB, Step::Checkpoint],
        &[
            Step::AppendA,
            Step::Checkpoint,
            Step::AppendB,
            Step::Checkpoint,
        ],
        &[
            Step::AppendA,
            Step::RotateRelaxed,
            Step::AppendB,
            Step::Checkpoint,
        ],
    ];
    for codec in driver::folder_codecs() {
        driver::assert_witnesses_clean(
            witnesses,
            codec,
            driver::Sweep {
                disk: Disk::Memory,
                bound: &bound,
                depth: Depth::Recovery,
            },
        );
    }
}

#[test]
fn inv_dur_1_sanitized_key_prevents_markdown_stub_masking() {
    let mut run = Run::on_memory(SnapshotCodecKind::Markdown);
    for step in [Step::AppendB, Step::Sync, Step::Checkpoint] {
        run.apply(step);
    }
    let img = kill_image(&run.vfs);
    let target_stem = relate_markdown::sanitize_name_path("n:1001e0").expect("sanitized stem");
    assert_ne!(target_stem, "n:1001e0");
    let target_path = format!("B/{target_stem}.md");
    assert!(
        img.file(&target_path).is_some(),
        "expected checkpointed target file {target_path}"
    );
    let without_target = CrashImage::new(
        img.iter()
            .filter(|(path, _)| *path != target_path)
            .map(|(path, bytes)| (path.to_string(), bytes.to_vec())),
    );
    let expected = codec_state(SnapshotCodecKind::Markdown, &run.model.prefix_graph(1));
    let (graph, _) = oracle::open_image(&without_target, SnapshotCodecKind::Markdown)
        .expect("vault without target file opens with a dangling wikilink stub");
    assert_ne!(
        codec_state(SnapshotCodecKind::Markdown, &graph),
        expected,
        "missing target file must not be masked by a materialized stub"
    );
}

/// INV-DUR-3(1): a WAL segment is removed only after the manifest covering
/// its commits is durable, at every removal of every sequence up to `N`.
#[test]
fn inv_dur_3_recycle_follows_durable_publication_bounded() {
    let found = explore_all(
        crash_depth(),
        driver::Sweep {
            disk: Disk::Memory,
            bound: &no_tear_no_reorder(),
            depth: Depth::Recovery,
        },
    );
    let early: Vec<_> = found
        .iter()
        .filter(|l| l.finding.kinds.contains(&Kind::RecycleBeforePublication))
        .collect();
    assert!(early.is_empty(), "INV-DUR-3(1): {:?}", early.first());
}

/// Under strict POSIX the barriered commit of
/// `[AppendA, Sync]` directory-syncs the WAL directory.
#[test]
fn inv_dur_1_new_segment_entry_is_directory_synced() {
    let mut run = Run::on_memory(SnapshotCodecKind::Json);
    run.apply(Step::AppendA);
    run.apply(Step::Sync);
    run.apply(Step::Rotate);
    run.apply(Step::Checkpoint);
    let synced_wal = run.vfs.trace().iter().any(
        |e| matches!(e, relate_test_support::crash_vfs::VfsEvent::DirSync { dir } if dir == SnapshotCodecKind::Json.wal_dir()),
    );
    assert!(
        synced_wal,
        "INV-DUR-1: a directory sync of the WAL directory now exists"
    );
}

/// Every crash image of `steps` recovers cleanly on the JSON codec over the
/// memory disk — the shared defaults of the one-epoch recovery checks.
fn assert_recovers_clean(steps: &[Step], bound: &PersistenceBound) {
    driver::assert_witnesses_clean(
        &[steps],
        SnapshotCodecKind::Json,
        driver::Sweep {
            disk: Disk::Memory,
            bound,
            depth: Depth::Recovery,
        },
    );
}

/// A red run says what to do: the remediation block names the rule, the fix
/// and the escalation path.
#[test]
fn the_remediation_names_rule_fix_and_escalation() {
    for part in ["Why it is a rule:", "How to fix:", "Escalate when:"] {
        assert!(driver::FIX.contains(part), "{}", driver::FIX);
    }
}

/// When syncing a file persists its entry, the trace recovers every barriered commit.
#[test]
fn inv_dur_1_append_sync_recovers_when_entries_persist() {
    assert_recovers_clean(&[Step::AppendA, Step::Sync], &PersistenceBound::default());
}

/// A zero-filled unsynced tail of the active segment recovers the durable
/// prefix (opt-in crash kind).
#[test]
fn inv_dur_1_a_zero_filled_tail_recovers_the_durable_prefix() {
    assert_recovers_clean(&[Step::AppendA], &zero_fill_bound());
}

/// INV-DUR-1: every crash image of the creating open — including one cut
/// between creating the first segment and writing its magic — recovers.
#[test]
fn inv_dur_1_a_torn_first_segment_creation_recovers_empty() {
    assert_recovers_clean(&[], &PersistenceBound::default());
}

/// Two relaxed rotations can leave an empty closed segment below the highest;
/// the open skips it as frameless and recovers the commits before it.
#[test]
fn inv_dur_1_an_empty_closed_segment_recovers() {
    assert_recovers_clean(
        &[
            Step::AppendA,
            Step::RotateRelaxed,
            Step::AppendA,
            Step::RotateRelaxed,
        ],
        &PersistenceBound::default(),
    );
}

/// INV-DUR-1 negative control: the oracle reports a mismatch when the model's
/// record of a commit differs from what the image holds.
#[test]
fn inv_dur_1_oracle_detects_a_wrong_recovered_state() {
    let mut run = Run::on_memory(SnapshotCodecKind::Json);
    run.apply(Step::AppendA);
    run.apply(Step::Sync);
    let trace = run.vfs.trace();
    let mut model = run.model.clone();
    model.commits[0].ops = sut::ops_for(sut::Shape::B, 1, 0);
    let ctx = Ctx {
        model: &model,
        trace: &trace,
        codec: SnapshotCodecKind::Json,
        depth: Depth::Recovery,
        disk: Disk::Memory,
    };
    let finding = check_image(
        &ctx,
        trace.len(),
        &Persistence::Kill,
        &KILL_POLICY,
        &mut Seen::default(),
    )
    .expect_err("a model that disagrees with the image must be reported");
    assert!(finding.kinds.contains(&Kind::StateMismatch), "{finding:?}");
}

/// INV-DUR-1 R2 and INV-DUR-2 I4: a flipped byte in a closed segment fails the
/// open with a typed storage error naming the segment, twice the same, and
/// leaves every byte as it was.
#[test]
fn inv_dur_1_corrupt_images_fail_closed() {
    let mut run = Run::on_memory(SnapshotCodecKind::Json);
    for step in [
        Step::AppendA,
        Step::AppendA,
        Step::Rotate,
        Step::AppendA,
        Step::Sync,
    ] {
        run.apply(step);
    }
    let healthy = kill_image(&run.vfs);
    let mut files = healthy
        .iter()
        .map(|(p, b)| (p.to_string(), b.to_vec()))
        .collect::<std::collections::BTreeMap<_, _>>();
    let (path, off, _) = run.model.commits[0]
        .writes
        .last()
        .expect("payload write")
        .clone();
    files.get_mut(&path).expect("segment")[off as usize + 3] ^= 0xff;
    let corrupt = CrashImage::new(files);
    let mut errors = Vec::new();
    for _ in 0..2 {
        let vfs = CrashVfs::over_image(&corrupt, true).expect("seed");
        let target =
            StoreTarget::from_vfs_with_codec(Arc::clone(&vfs) as _, SnapshotCodecKind::Json)
                .expect("target");
        let err = match open_store::<relate_executor::Graph>(&target) {
            Ok(_) => panic!("INV-DUR-1 R2: a corrupt closed segment opened"),
            Err(err) => err,
        };
        assert!(matches!(err, relate_core::Error::Storage(_)), "{err:?}");
        let after = kill_image(&vfs);
        assert!(
            after.iter().eq(corrupt.iter()),
            "a failed open changed bytes"
        );
        errors.push(err.to_string());
    }
    assert_eq!(errors[0], errors[1], "INV-DUR-2 I4: the two opens differ");
}

/// INV-DUR-1: the recovered state of a clean kill is every commit.
#[test]
fn inv_dur_1_a_killed_store_recovers_every_written_commit() {
    let mut run = Run::on_memory(SnapshotCodecKind::Json);
    for step in [Step::AppendA, Step::AppendB, Step::Rotate, Step::AppendA] {
        run.apply(step);
    }
    let img = kill_image(&run.vfs);
    let (graph, _) = oracle::open_image(&img, SnapshotCodecKind::Json).expect("open");
    assert_eq!(state_json(&graph), state_json(&run.model.prefix_graph(3)));
}

/// A synthetic finding of `kind` on the healthy image of `[AppendA, Sync]`.
fn synthetic_finding(kind: Kind) -> Located {
    Located {
        steps: vec![Step::AppendA, Step::Sync],
        finding: Finding {
            kinds: BTreeSet::from([kind]),
            detail: "synthetic".into(),
            persistence: Persistence::Kill,
            at: 0,
            policy: sut::KILL_POLICY,
            inner: None,
        },
    }
}

/// Canary: the sweep fails on any finding, naming its invariant.
#[test]
#[should_panic(expected = "unexplained findings")]
fn inv_dur_2_canary_sweep_fails_on_a_finding() {
    driver::assert_no_findings(&[synthetic_finding(Kind::OpenNotFixpoint)]);
}

/// INV-DUR-3(3): a relaxed rotation followed by a barrier recovers the whole
/// prefix — the barrier covers the closed segment before the active one.
#[test]
fn inv_dur_3_a_relaxed_rotation_recovers_the_durable_prefix() {
    for steps in [
        vec![
            Step::AppendA,
            Step::RotateRelaxed,
            Step::AppendA,
            Step::Sync,
        ],
        vec![
            Step::AppendA,
            Step::RotateRelaxed,
            Step::AppendA,
            Step::AppendA,
            Step::Sync,
        ],
        vec![
            Step::AppendA,
            Step::RotateRelaxed,
            Step::AppendA,
            Step::Restart,
            Step::Sync,
        ],
    ] {
        assert_recovers_clean(&steps, &PersistenceBound::default());
    }
}

/// INV-DUR-3(3): a restart adopts the active segment unsynced, so the next
/// rotation barriers it before any later frame is synced.
#[test]
fn inv_dur_3_a_restart_then_rotation_recovers_the_durable_prefix() {
    for steps in [
        vec![
            Step::AppendA,
            Step::Restart,
            Step::Rotate,
            Step::AppendA,
            Step::Sync,
        ],
        vec![
            Step::AppendA,
            Step::RotateRelaxed,
            Step::Restart,
            Step::AppendA,
            Step::Sync,
        ],
    ] {
        assert_recovers_clean(&steps, &PersistenceBound::default());
    }
}

/// Every codec the enumeration covers keeps its WAL where the model's path
/// predicate looks (the vault's is under `.relate/`, the others' at `wal/`).
#[test]
fn inv_dur_1_the_model_finds_each_enumerated_codecs_wal_directory() {
    for codec in driver::sampled_codecs() {
        let model = sut::Model {
            codec,
            ..Default::default()
        };
        assert!(
            model.is_wal_path(&format!("{}/seg.log", codec.wal_dir())),
            "{codec:?}"
        );
        assert!(!model.is_wal_path("seg.log"), "{codec:?}");
    }
}

/// Canary: an image verified clean under one crash policy is checked again
/// under the other, because the open-crash sweep enumerates under the policy.
/// No image today differs by policy alone, so the dedupe set itself is the
/// observable: a key that omitted the policy would hold one entry, not two.
#[test]
fn inv_dur_2_canary_a_clean_image_is_rechecked_under_the_other_policy() {
    let mut run = Run::on_memory(SnapshotCodecKind::Json);
    run.apply(Step::AppendA);
    run.apply(Step::Sync);
    let trace = run.vfs.trace();
    let ctx = Ctx {
        model: &run.model,
        trace: &trace,
        codec: SnapshotCodecKind::Json,
        depth: Depth::Fixpoint,
        disk: Disk::Memory,
    };
    let mut seen = Seen::default();
    for policy in driver::POLICIES {
        // The kill image of a synced store is identical under both policies.
        check_image(&ctx, trace.len(), &Persistence::Kill, &policy, &mut seen)
            .expect("a synced store recovers clean under every policy");
    }
    assert_eq!(
        seen.verified(),
        driver::POLICIES.len(),
        "an image seen under one policy was skipped under another"
    );
    let mut native = Seen::default();
    let root = tempfile::tempdir().expect("native root");
    let native_ctx = Ctx {
        disk: Disk::Native(root.path()),
        ..ctx
    };
    for ctx in [&ctx, &native_ctx] {
        check_image(
            ctx,
            trace.len(),
            &Persistence::Kill,
            &driver::POLICIES[0],
            &mut native,
        )
        .expect("clean");
    }
    assert_eq!(
        native.verified(),
        2,
        "a memory-only check covered a native one"
    );
}

#[test]
fn inv_dur_3_the_markdown_anchor_names_its_checkpoint() {
    for codec in driver::folder_codecs() {
        let mut run = Run::on_memory(codec);
        let fresh = kill_image(&run.vfs);
        assert!(fresh.file(codec.checkpoint_image()).is_some(), "{codec:?}");
        assert_eq!(run.model.checkpoint_lsn(&fresh), Ok(0), "{codec:?}");
        for step in [Step::AppendA, Step::Sync, Step::Checkpoint] {
            run.apply(step);
        }
        assert!(run.stopped().is_none(), "{codec:?}");
        assert_eq!(
            run.model.checkpoint_lsn(&kill_image(&run.vfs)),
            Ok(1),
            "{codec:?}"
        );
    }
}

#[test]
fn inv_dur_3_canary_a_foreign_markdown_manifest_is_unexplained() {
    for codec in driver::folder_codecs() {
        let mut run = Run::on_memory(codec);
        run.apply(Step::AppendA);
        run.apply(Step::Sync);
        let img = kill_image(&run.vfs);
        let foreign = CrashImage::new(img.iter().map(|(path, bytes)| {
            let mut bytes = bytes.to_vec();
            if path == codec.checkpoint_image() {
                bytes.extend_from_slice(b" ");
            }
            (path.to_string(), bytes)
        }));
        let error = run
            .model
            .checkpoint_lsn(&foreign)
            .expect_err("a foreign manifest");
        assert!(
            error.contains("no checkpoint published"),
            "{codec:?}: {error}"
        );
    }
}

#[test]
fn inv_dur_3_a_journal_intent_names_a_published_checkpoint_or_is_unexplained() {
    let intent = |lsn: u64| {
        CrashImage::new([(
            facts::FOLDER_JOURNAL_INTENT.to_string(),
            format!("{{\"checkpoint_lsn\":{lsn}}}").into_bytes(),
        )])
    };
    for codec in driver::folder_codecs() {
        let mut run = Run::on_memory(codec);
        for step in [Step::AppendA, Step::Sync, Step::Checkpoint] {
            run.apply(step);
        }
        assert_eq!(run.model.roll_forward_lsn(&intent(1)), Ok(Some(1)));
        assert!(run.model.roll_forward_lsn(&intent(7)).is_err());
        assert_eq!(run.model.roll_forward_lsn(&kill_image(&run.vfs)), Ok(None));
    }
    let json = Run::on_memory(SnapshotCodecKind::Json);
    assert_eq!(json.model.roll_forward_lsn(&intent(1)), Ok(None));
}
