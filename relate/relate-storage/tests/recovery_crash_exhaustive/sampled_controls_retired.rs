//! Retired sampled-tier defect witnesses: each previously listed defect now
//! runs cleanly with zero findings.

use relate_storage::SnapshotCodecKind;

use super::{assert_codec_witness_clean, checkpoint_calls, Op, Step};

#[test]
fn killed_journal_clear_followed_by_checkpoint_recovers_cleanly() {
    for codec in crate::driver::folder_codecs() {
        let (total, rotation) = checkpoint_calls(codec, &[]);
        assert!(
            rotation + 1 < total,
            "{codec:?}: checkpoint has post-pin calls"
        );
        for after in (rotation + 1)..total {
            let ops = [
                Op::Killed(Step::Checkpoint, after),
                Op::Plain(Step::Checkpoint),
            ];
            let ran = assert_codec_witness_clean(&ops, codec);
            assert!(
                !ran.trail.kills.is_empty(),
                "{codec:?} after={after}: checkpoint kill must fire"
            );
        }
    }
}

#[test]
fn retired_rel8_4189_witness_runs_cleanly_on_folder_codecs() {
    for codec in crate::driver::folder_codecs() {
        let (total, rotation) = checkpoint_calls(codec, &[Step::AppendA, Step::AppendB]);
        assert!(
            rotation + 1 < total,
            "{codec:?}: checkpoint has post-pin calls"
        );
        for after in (rotation + 1)..total {
            let ops = [
                Op::Killed(Step::AppendA, 3),
                Op::Plain(Step::AppendB),
                Op::Killed(Step::Checkpoint, after),
                Op::Plain(Step::PowerCut),
            ];
            let ran = assert_codec_witness_clean(&ops, codec);
            assert!(
                !ran.trail.kills.is_empty(),
                "{codec:?} after={after}: checkpoint kill must fire"
            );
        }
    }
}

#[test]
fn retired_rel8_4190_witnesses_run_cleanly_on_parquet() {
    if !SnapshotCodecKind::Parquet.is_compiled() {
        return;
    }
    let witnesses: &[&[Op]] = &[
        &[
            Op::Plain(Step::AppendA),
            Op::Plain(Step::Checkpoint),
            Op::Killed(Step::Checkpoint, 8),
        ],
        &[
            Op::Plain(Step::AppendA),
            Op::Plain(Step::Checkpoint),
            Op::Killed(Step::Checkpoint, 8),
            Op::Plain(Step::Checkpoint),
        ],
        &[
            Op::Plain(Step::AppendB),
            Op::Plain(Step::Checkpoint),
            Op::Killed(Step::Checkpoint, 12),
        ],
        &[
            Op::Plain(Step::AppendA),
            Op::Plain(Step::Checkpoint),
            Op::Killed(Step::Checkpoint, 8),
            Op::Plain(Step::RotateRelaxed),
            Op::Plain(Step::AppendA),
        ],
        &[
            Op::Plain(Step::AppendA),
            Op::Plain(Step::Checkpoint),
            Op::Killed(Step::Checkpoint, 8),
            Op::Plain(Step::AppendA),
        ],
        &[
            Op::Plain(Step::AppendA),
            Op::Plain(Step::Checkpoint),
            Op::Killed(Step::Checkpoint, 8),
            Op::Plain(Step::AppendB),
        ],
        &[
            Op::Plain(Step::AppendA),
            Op::Plain(Step::Checkpoint),
            Op::Killed(Step::Checkpoint, 8),
            Op::Plain(Step::Sync),
        ],
        &[
            Op::Plain(Step::AppendA),
            Op::Plain(Step::Checkpoint),
            Op::Killed(Step::Checkpoint, 8),
            Op::Plain(Step::AppendA),
            Op::Plain(Step::Rotate),
        ],
        &[
            Op::Plain(Step::AppendA),
            Op::Plain(Step::Checkpoint),
            Op::Killed(Step::Checkpoint, 8),
            Op::Plain(Step::Restart),
            Op::Plain(Step::AppendA),
        ],
    ];
    for ops in witnesses {
        assert_codec_witness_clean(ops, SnapshotCodecKind::Parquet);
    }
}

#[test]
fn retired_rel8_4198_witnesses_run_cleanly_on_parquet() {
    if !SnapshotCodecKind::Parquet.is_compiled() {
        return;
    }
    let witnesses: &[&[Op]] = &[
        &[
            Op::Killed(Step::Checkpoint, 4),
            Op::Plain(Step::AppendA),
            Op::Plain(Step::Checkpoint),
        ],
        &[
            Op::Plain(Step::AppendA),
            Op::Plain(Step::Rotate),
            Op::Killed(Step::Checkpoint, 4),
            Op::Killed(Step::Checkpoint, 1),
        ],
        &[
            Op::Killed(Step::Checkpoint, 4),
            Op::Plain(Step::AppendB),
            Op::Plain(Step::Checkpoint),
        ],
        &[
            Op::Plain(Step::AppendA),
            Op::Killed(Step::Checkpoint, 10),
            Op::Plain(Step::RotateRelaxed),
            Op::Plain(Step::Checkpoint),
        ],
        &[
            Op::Plain(Step::AppendA),
            Op::Killed(Step::Checkpoint, 10),
            Op::Plain(Step::Sync),
            Op::Plain(Step::Checkpoint),
        ],
        &[
            Op::Plain(Step::AppendA),
            Op::Killed(Step::Checkpoint, 10),
            Op::Plain(Step::Rotate),
            Op::Plain(Step::Checkpoint),
        ],
        &[
            Op::Plain(Step::AppendA),
            Op::Killed(Step::Checkpoint, 10),
            Op::Plain(Step::Restart),
            Op::Plain(Step::Checkpoint),
        ],
    ];
    for ops in witnesses {
        assert_codec_witness_clean(ops, SnapshotCodecKind::Parquet);
    }
}
