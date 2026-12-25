//! The follower half of the WAL state machine (ADR-0268, ADR-0137).
//!
//! [`FollowerSut`] is one read-only follower handle over the same VFS and
//! prefix as the writer, opened lazily by the first `Follow` transition with
//! `Wal::open_readonly` at the SUT's checkpoint LSN. A `Follow` polls through
//! the public `poll_follow` until `Idle`, committing the cursor after every
//! `Records` batch the way a follower applying the batch does, then holds what
//! it delivered to the reference model's commit sequence with
//! [`check_follow_batches`].
//!
//! # What a follow asserts
//!
//! - **Bound.** No batch holds more than [`FOLLOW_BATCH_RECORDS`] records
//!   (ADR-0555: a long backlog arrives over successive polls).
//! - **Continuity.** The batches, in order, are exactly the model's commits
//!   above what the follower had already delivered: same LSNs, same op
//!   digests, no gap, no duplicate, nothing past the writer's tip.
//! - **Monotonic cursor.** The cursor `(lsn, seg_id, offset)` never moves back
//!   across batches, across `Follow` transitions, or across a writer `Reload`;
//!   the committed follower LSN is checked after every transition.
//!
//! # What the model predicts, and what it does not
//!
//! A fresh follower rests at the log's tip, so it delivers what the writer
//! appends *after* it opened; history below is the snapshot's business, and
//! the model keeps no expectation for it.
//!
//! A `Gap` is permitted in exactly two situations, and is a failure in every
//! other:
//!
//! 1. the follower is behind the checkpoint: its LSN is below the checkpoint
//!    LSN handed to `poll_follow`, so the segment its cursor rests in may have
//!    been recycled and the records it needs may be gone (`follow_walk` yields
//!    a `Gap` whenever the cursor's segment is gone and the follower is
//!    behind the checkpoint, whether or not the records it still needs
//!    survive: the follower is told to reload rather than verify);
//! 2. a kill or a power cut has made the segment layout unknown (the same
//!    reason the writer model stops predicting the segment count).
//!
//! On a permitted `Gap` the follower is reopened fresh and its continuity and
//! cursor bookkeeping start over. A permitted `Gap` is a permission, not a
//! prediction: the model does not insist that one happens.
//!
//! # Pinned engine defects (the leftover segment)
//!
//! These are known engine defects (ticket: REL8-4326); this gate passing is
//! not a clean bill for the follower.
//!
//! A kill that tears a segment's first frame leaves a segment the reopen
//! starts past, and a later checkpoint's recycle does not drop it. Three
//! follower misbehaviours follow from that leftover. Each is accepted only
//! when the harness *recognises the leftover* in the real directory
//! ([`Leftover::recognise`]: a kill has run, a checkpoint has recycled, and
//! the WAL directory still holds a segment with a record at or below the
//! recycled-up-to LSN), plus its own
//! exact-shape conditions; each is counted and pinned by a control (never
//! silent); the follower is then reopened fresh, as after a `Gap`:
//!
//! - **Short `Idle`** (`short_idles`): a follower resting in the leftover is
//!   not handed a `Gap` when a checkpoint recycles every record it had not
//!   consumed. `follow_walk` skips its lost-records test whenever the cursor's
//!   segment still exists, the walk finds nothing, and `poll_follow` answers
//!   `Idle` while the follower is short of the writer. Accepted only when the
//!   follower is below the recycled-up-to LSN and the whole shortfall is
//!   recycled.
//! - **Committed LSN regression** (`lsn_regressions`): a follower opened over
//!   the leftover starts at the checkpoint LSN (`open_readonly`), but its
//!   cursor rests at the leftover's last frame, below it; the first `Idle`
//!   poll commits that cursor and the follower's LSN falls back.
//! - **Poll error** (`poll_errors`): with the cursor's segment recycled, the
//!   walk restarts at the leftover, the oldest segment left, and reads its
//!   frames (below the follower's LSN) against the follower's commit
//!   timestamp: `poll_follow` returns the storage error "non-increasing or
//!   unsupported WAL commit timestamp" instead of a `Gap` or `Idle`.
//!
//! The controls named `..._pins_the_leftover_defect` fail when the engine no
//! longer behaves so, so each permission is removed with its fix.
//!
//! The unmodelled set is this and nothing else: (a) a power cut replaces the
//! VFS, so the follower dies with the process and restarts lazily at the new
//! tip (it is dropped, never polled against the old image); (b) the order and
//! sizes of the batches below the bound, which the walk decides.

use std::sync::Arc;

use relate_executor::RedoOp;
use relate_storage::{Vfs, Wal, WalCatchUp};

use super::wal_model::{op_digest, segment_count, KillHistory, WalModelState};

/// The most records one `poll_follow` returns. Mirrors `FOLLOW_BATCH_RECORDS`
/// in `relate-storage/src/wal/follow.rs`, which is not visible to an
/// integration test. If the engine's bound changes on purpose, change both
/// (with the ADR that moved it); never raise this to make a run pass.
pub const FOLLOW_BATCH_RECORDS: usize = 1024;

/// The largest `AppendMany` run: past the follow bound, so one backlog needs
/// more than one poll.
pub const MAX_APPEND_MANY: usize = 1500;

/// The ops of one `AppendMany` commit: one small node create, keyed by the
/// commit's LSN so no two commits carry the same digest.
pub fn many_ops(lsn: u64) -> Vec<RedoOp> {
    vec![RedoOp::CreateNode {
        id: i64::try_from(lsn).expect("a test LSN fits an i64"),
        labels: Default::default(),
        properties: Default::default(),
    }]
}

/// The storage error text a poll over the leftover segment fails with.
const PINNED_POLL_ERROR: &str = "non-increasing or unsupported WAL commit timestamp";

/// Whether the harness recognises the leftover layout a kill leaves: a
/// segment file the recycle should have dropped. Observed from the real
/// directory, not assumed: a kill has run, a checkpoint has recycled
/// (`recycled_upto > 0`), the directory lists more than one segment file, and
/// the oldest record still on disk lies at or below the recycled-up-to LSN
/// (a record the recycle owed the disk), or there is none (a frameless
/// leftover: a second segment file no record justifies).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Leftover {
    Absent,
    Recognised,
}

impl Leftover {
    pub fn recognise(
        kill: KillHistory,
        recycled_upto: u64,
        segment_files: usize,
        oldest_on_disk: Option<u64>,
    ) -> Self {
        let recycled_record_remains = oldest_on_disk.is_none_or(|lsn| lsn <= recycled_upto);
        if kill == KillHistory::Killed
            && recycled_upto > 0
            && segment_files > 1
            && recycled_record_remains
        {
            Self::Recognised
        } else {
            Self::Absent
        }
    }

    fn observe(model: &WalModelState, vfs: &Arc<dyn Vfs>, prefix: &str) -> Self {
        let segment_files = segment_count(&**vfs, prefix);
        let oldest_on_disk = if segment_files > 1 {
            let reader = Wal::open_readonly(
                Arc::clone(vfs),
                prefix,
                0,
                relate_core::Error::WAL_PAYLOAD_CAP_BYTES,
            )
            .expect("a read-only handle opens over the writer's WAL");
            reader
                .replay(0)
                .expect("the WAL directory replays")
                .iter()
                .map(|record| record.lsn)
                .min()
        } else {
            None
        };
        Self::recognise(
            model.kill_history(),
            model.recycled_upto(),
            segment_files,
            oldest_on_disk,
        )
    }
}

/// The three pinned defects; each owns the "engine fixed" decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PinnedDefect {
    ShortIdle,
    LsnRegression,
    PollError,
}

impl PinnedDefect {
    /// `Err` when a control's sequence no longer drove the defect (`hits` is
    /// the permitted-and-counted occurrences): the engine is fixed, so the
    /// permission goes.
    pub fn still_reproduces(self, hits: usize) -> Result<(), String> {
        if hits > 0 {
            return Ok(());
        }
        let (name, cue) = match self {
            Self::ShortIdle => ("short Idle", "the short-Idle permission"),
            Self::LsnRegression => ("follower LSN regression", "the LSN-regression permission"),
            Self::PollError => ("poll error", "the poll-error permission"),
        };
        Err(format!(
            "the pinned {name} no longer reproduces: the engine defect is fixed, remove this permission (REL8-4326): delete {cue} in follow_model.rs and its control"
        ))
    }
}

/// An `Idle` short of the model is the pinned short-Idle defect only over the
/// recognised leftover, with the follower below the recycled-up-to LSN, the
/// tip itself recycled (so every missing record is) and records missing.
/// What did arrive must also be an exact prefix (the caller checks that).
pub fn permits_short_idle(
    leftover: Leftover,
    follower_lsn: u64,
    recycled_upto: u64,
    tip: u64,
    delivered: usize,
    expected: usize,
) -> bool {
    leftover == Leftover::Recognised
        && follower_lsn < recycled_upto
        && tip <= recycled_upto
        && delivered < expected
}

/// A committed LSN below the tip at `Idle` is the pinned regression only over
/// the recognised leftover.
pub fn permits_lsn_regression(leftover: Leftover, committed: u64, tip: u64) -> Result<(), String> {
    if leftover == Leftover::Recognised && committed < tip {
        return Ok(());
    }
    Err(format!(
        "a follower at Idle must have committed the writer's tip {tip}, not {committed}: its LSN may fall back only over the leftover segment a kill left (pinned defect REL8-4326, leftover {leftover:?}, see the module docs); anything else is an engine defect, file it with this transition sequence"
    ))
}

/// A failed poll is the pinned error only over the recognised leftover and
/// with the pinned text.
pub fn permits_poll_error(leftover: Leftover, text: &str) -> Result<(), String> {
    if leftover == Leftover::Recognised && text.contains(PINNED_POLL_ERROR) {
        return Ok(());
    }
    Err(format!(
        "poll_follow failed over a memory WAL: {text}; only the pinned leftover error ({PINNED_POLL_ERROR:?}, pinned defect REL8-4326) over the recognised leftover segment is permitted (leftover {leftover:?}): engine defect, file it with this transition sequence"
    ))
}

/// One delivered record as the check sees it: its LSN and the digest of its ops.
pub type Delivered = (u64, u64);

/// A follower cursor's position: the part of `WalCursor` the check orders.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorPos {
    pub lsn: u64,
    pub seg_id: u32,
    pub offset: u64,
}

impl CursorPos {
    /// `Err` names the component that moved back from `earlier` to `self`.
    fn follows(self, earlier: CursorPos) -> Result<(), String> {
        if self.lsn < earlier.lsn {
            return Err(format!("lsn {} -> {}", earlier.lsn, self.lsn));
        }
        if self.seg_id < earlier.seg_id {
            return Err(format!("segment {} -> {}", earlier.seg_id, self.seg_id));
        }
        if self.seg_id == earlier.seg_id && self.offset < earlier.offset {
            return Err(format!(
                "offset {} -> {} within segment {}",
                earlier.offset, self.offset, self.seg_id
            ));
        }
        Ok(())
    }
}

/// Hold one follow's batches to the model: `expected` is the model's commits
/// above what the follower had delivered, `batches` what the polls returned
/// (in order), `cursors` the cursor each batch came with, and `previous` the
/// last cursor an earlier follow ended on (none after a fresh open). Every
/// message names the rule broken and where the fix goes.
pub fn check_follow_batches(
    expected: &[Delivered],
    batches: &[Vec<Delivered>],
    cursors: &[CursorPos],
    previous: Option<CursorPos>,
) -> Result<(), String> {
    if batches.len() != cursors.len() {
        return Err(format!(
            "follow harness bug: {} batches but {} cursors; every Records batch carries one cursor",
            batches.len(),
            cursors.len()
        ));
    }
    for (index, batch) in batches.iter().enumerate() {
        if batch.is_empty() {
            return Err(format!(
                "empty follow batch {index}: a Records outcome must carry at least one record, or a follower polling it never advances; fix follow_walk (relate-storage/src/wal/follow.rs)"
            ));
        }
        if batch.len() > FOLLOW_BATCH_RECORDS {
            return Err(format!(
                "follow batch bound broken: batch {index} holds {} records, above FOLLOW_BATCH_RECORDS = {FOLLOW_BATCH_RECORDS} (ADR-0555: a poll returns a bounded batch, a long backlog arrives over successive polls); fix the walk in relate-storage/src/wal/follow.rs, never raise the bound here",
                batch.len()
            ));
        }
    }
    let mut seen = 0usize;
    for (got_lsn, got_digest) in batches.iter().flatten().copied() {
        let Some(&(want_lsn, want_digest)) = expected.get(seen) else {
            return Err(format!(
                "follow continuity broken: record {got_lsn} delivered past the writer's tip (the model expected {} records); a follower never shows a record the writer has not appended (ADR-0137): engine defect, file it with this transition sequence",
                expected.len()
            ));
        };
        if got_lsn < want_lsn {
            return Err(format!(
                "follow continuity broken: duplicate record {got_lsn} (already delivered, expected {want_lsn} next); a follower applies each record once (ADR-0137): engine defect, file it with this transition sequence"
            ));
        }
        if got_lsn > want_lsn {
            return Err(format!(
                "follow continuity broken: gap, record {got_lsn} delivered where {want_lsn} was next; a skipped record must be a Gap outcome, never silent (ADR-0441): engine defect, file it with this transition sequence"
            ));
        }
        if got_digest != want_digest {
            return Err(format!(
                "follow continuity broken: record {got_lsn} carries other ops than the writer appended (digest {got_digest:#x}, model {want_digest:#x}): engine defect, file it with this transition sequence"
            ));
        }
        seen += 1;
    }
    if seen < expected.len() {
        return Err(format!(
            "follow continuity broken: the follower reached Idle after {seen} of {} records, the first missing is {}; Idle means caught up (ADR-0137): engine defect, file it with this transition sequence",
            expected.len(),
            expected[seen].0
        ));
    }
    let mut chain = previous;
    for (batch, cursor) in batches.iter().zip(cursors) {
        let batch_end = batch.last().expect("empty batches were refused above").0;
        if cursor.lsn != batch_end {
            return Err(format!(
                "follow cursor disagrees with its batch: cursor lsn {} but the batch ends at {batch_end}; the cursor rests after the last record delivered (ADR-0137): engine defect",
                cursor.lsn
            ));
        }
        if let Some(earlier) = chain {
            cursor.follows(earlier).map_err(|moved| {
                format!(
                    "follow cursor moved back ({moved}): a follower cursor is monotonic across polls, follows and writer reloads (ADR-0137); the cursor is committed only by commit_follow_cursor: engine defect, file it with this transition sequence"
                )
            })?;
        }
        chain = Some(*cursor);
    }
    Ok(())
}

/// How one poll loop ended.
enum PollEnd {
    Idle,
    Gap,
    /// `poll_follow` returned an error: its text.
    Failed(String),
    /// The poll budget ran out with neither: a livelock.
    Spun,
}

/// An open follower and what the harness has recorded about it: the record
/// only exists while the handle does.
struct OpenFollower {
    handle: Wal,
    /// The LSN the follower has committed: delivered and applied.
    delivered_upto: u64,
    /// The last cursor a follow ended on (the monotonic chain), if any.
    last_cursor: Option<CursorPos>,
}

/// Where the follower is in its life: not yet opened (or dropped by a power
/// cut), or open.
#[derive(Default)]
enum Lifecycle {
    #[default]
    Closed,
    Open(Box<OpenFollower>),
}

/// The follower the SUT keeps beside the writer, and what the harness has
/// recorded about it.
#[derive(Default)]
pub struct FollowerSut {
    lifecycle: Lifecycle,
    gaps: usize,
    short_idles: usize,
    lsn_regressions: usize,
    poll_errors: usize,
    last_batches: Vec<usize>,
}

/// What a follow's polls returned.
struct Polled {
    end: PollEnd,
    batches: Vec<Vec<Delivered>>,
    cursors: Vec<CursorPos>,
}

impl FollowerSut {
    /// The follower dies with the process (a power cut replaces the VFS); the
    /// next `Follow` opens a fresh one at the new tip.
    pub fn restart(&mut self) {
        self.lifecycle = Lifecycle::Closed;
    }

    /// Permitted `Gap`s that have reopened the follower since it was built.
    pub fn gaps(&self) -> usize {
        self.gaps
    }

    /// `Idle` answers short of the writer that the pinned defect permitted
    /// (see the module docs); zero once the engine yields a `Gap` there.
    pub fn short_idles(&self) -> usize {
        self.short_idles
    }

    /// First `Idle`s after which the follower's committed LSN fell below
    /// where it opened, as the pinned defect permits (see the module docs).
    pub fn lsn_regressions(&self) -> usize {
        self.lsn_regressions
    }

    /// Polls that failed with the pinned storage error (see the module docs).
    pub fn poll_errors(&self) -> usize {
        self.poll_errors
    }

    /// The record counts of the batches the last `Follow` delivered.
    pub fn last_batches(&self) -> &[usize] {
        &self.last_batches
    }

    /// After every transition: a writer `Reload` (or anything else the writer
    /// does) never moves the follower's committed LSN.
    pub fn check_unmoved(&self) {
        if let Lifecycle::Open(open) = &self.lifecycle {
            assert_eq!(
                open.handle.lsn, open.delivered_upto,
                "the follower's committed LSN moved without a commit_follow_cursor: a writer reload must not move a follower cursor (ADR-0137): engine or harness defect"
            );
        }
    }

    fn open(&mut self, vfs: &Arc<dyn Vfs>, prefix: &str, checkpoint_lsn: u64, tip: u64) {
        let handle = Wal::open_readonly(
            Arc::clone(vfs),
            prefix,
            checkpoint_lsn,
            relate_core::Error::WAL_PAYLOAD_CAP_BYTES,
        )
        .expect("a read-only follower opens over the writer's WAL");
        assert_eq!(
            handle.lsn, tip,
            "a fresh follower must rest at the writer's tip: the model's LSN is {tip}"
        );
        self.lifecycle = Lifecycle::Open(Box::new(OpenFollower {
            delivered_upto: handle.lsn,
            last_cursor: None,
            handle,
        }));
    }

    /// The open follower; every caller runs only while it is open.
    fn opened(&self) -> &OpenFollower {
        match &self.lifecycle {
            Lifecycle::Open(open) => open,
            Lifecycle::Closed => panic!("the follower is open"),
        }
    }

    fn opened_mut(&mut self) -> &mut OpenFollower {
        match &mut self.lifecycle {
            Lifecycle::Open(open) => open,
            Lifecycle::Closed => panic!("the follower is open"),
        }
    }

    /// Poll until `Idle` or `Gap`, committing the cursor after each batch.
    fn poll_to_end(&mut self, checkpoint_lsn: u64, budget: usize) -> Polled {
        let handle = &mut self.opened_mut().handle;
        let mut polled = Polled {
            end: PollEnd::Spun,
            batches: Vec::new(),
            cursors: Vec::new(),
        };
        for _ in 0..budget {
            let outcome = match handle.poll_follow(checkpoint_lsn) {
                Ok(outcome) => outcome,
                Err(error) => {
                    polled.end = PollEnd::Failed(error.to_string());
                    break;
                }
            };
            match outcome {
                WalCatchUp::Idle => {
                    polled.end = PollEnd::Idle;
                    break;
                }
                WalCatchUp::Gap => {
                    polled.end = PollEnd::Gap;
                    break;
                }
                WalCatchUp::Records { records, cursor } => {
                    polled.batches.push(
                        records
                            .iter()
                            .map(|record| (record.lsn, op_digest(&record.ops)))
                            .collect(),
                    );
                    polled.cursors.push(CursorPos {
                        lsn: cursor.lsn,
                        seg_id: cursor.seg_id,
                        offset: cursor.offset,
                    });
                    handle
                        .commit_follow_cursor(cursor)
                        .expect("commit_follow_cursor on a read-only handle");
                }
            }
        }
        polled
    }

    /// One `Follow` transition: poll to `Idle` (or a `Gap`), then check.
    pub fn follow(
        &mut self,
        vfs: &Arc<dyn Vfs>,
        prefix: &str,
        checkpoint_lsn: u64,
        model: &WalModelState,
    ) {
        if matches!(self.lifecycle, Lifecycle::Closed) {
            self.open(vfs, prefix, checkpoint_lsn, model.lsn);
        }
        let expected = model.commit_digests_above(self.opened().delivered_upto);
        // A walk delivers at least one record per Records outcome, so more
        // polls than records plus the closing one is a livelock.
        let polled = self.poll_to_end(checkpoint_lsn, expected.len() + 2);
        self.last_batches = polled.batches.iter().map(Vec::len).collect();
        match &polled.end {
            PollEnd::Spun => panic!(
                "the follower never reached Idle in {} polls: a Records outcome that advances nothing is a livelock; fix follow_walk (relate-storage/src/wal/follow.rs)",
                expected.len() + 2
            ),
            PollEnd::Failed(text) => {
                if let Err(refusal) = permits_poll_error(Leftover::observe(model, vfs, prefix), text)
                {
                    panic!("{refusal}");
                }
                if let Err(failure) = self.check_delivered_prefix(&expected, &polled) {
                    panic!("before a poll error: {failure}");
                }
                self.poll_errors += 1;
                self.open(vfs, prefix, checkpoint_lsn, model.lsn);
            }
            PollEnd::Gap => {
                self.after_gap(vfs, prefix, checkpoint_lsn, model, &expected, &polled);
            }
            PollEnd::Idle => {
                if let Err(failure) = check_follow_batches(
                    &expected,
                    &polled.batches,
                    &polled.cursors,
                    self.opened().last_cursor,
                ) {
                    let leftover = Leftover::observe(model, vfs, prefix);
                    if !self.is_pinned_short_idle(leftover, model, &expected, &polled) {
                        panic!("{failure} (the pinned short-Idle permission, REL8-4326, does not apply: leftover {leftover:?})");
                    }
                    self.short_idles += 1;
                    self.open(vfs, prefix, checkpoint_lsn, model.lsn);
                    return;
                }
                if let Some(last) = polled.cursors.last() {
                    self.opened_mut().last_cursor = Some(*last);
                }
                let committed = self.opened().handle.lsn;
                if committed != model.lsn {
                    if let Err(refusal) = permits_lsn_regression(
                        Leftover::observe(model, vfs, prefix),
                        committed,
                        model.lsn,
                    ) {
                        panic!("{refusal}");
                    }
                    self.lsn_regressions += 1;
                    self.open(vfs, prefix, checkpoint_lsn, model.lsn);
                    return;
                }
                self.opened_mut().delivered_upto = model.lsn;
            }
        }
    }

    /// Whether an `Idle` short of the model is the pinned defect (see
    /// [`permits_short_idle`]) and what did arrive is an exact prefix.
    fn is_pinned_short_idle(
        &self,
        leftover: Leftover,
        model: &WalModelState,
        expected: &[Delivered],
        polled: &Polled,
    ) -> bool {
        let delivered: usize = polled.batches.iter().map(Vec::len).sum();
        permits_short_idle(
            leftover,
            self.opened().delivered_upto,
            model.recycled_upto(),
            model.lsn,
            delivered,
            expected.len(),
        ) && self.check_delivered_prefix(expected, polled).is_ok()
    }

    /// What arrived before a poll ended other than at `Idle` must still be an
    /// exact prefix of the model's commits.
    fn check_delivered_prefix(
        &self,
        expected: &[Delivered],
        polled: &Polled,
    ) -> Result<(), String> {
        let delivered: usize = polled.batches.iter().map(Vec::len).sum();
        check_follow_batches(
            &expected[..delivered.min(expected.len())],
            &polled.batches,
            &polled.cursors,
            self.opened().last_cursor,
        )
    }

    fn after_gap(
        &mut self,
        vfs: &Arc<dyn Vfs>,
        prefix: &str,
        checkpoint_lsn: u64,
        model: &WalModelState,
        expected: &[Delivered],
        polled: &Polled,
    ) {
        let behind_checkpoint = self.opened().delivered_upto < checkpoint_lsn;
        assert!(
            !model.layout_known() || behind_checkpoint,
            "unexpected follower Gap: the follower is at LSN {} (not behind the checkpoint {checkpoint_lsn}) and the layout is known (no kill or cut ran); a Gap is yielded only when the cursor's segment is gone and the follower is behind the checkpoint (ADR-0137, ADR-0441): engine defect, file it with this transition sequence, never widen the permitted set here",
            self.opened().delivered_upto
        );
        if let Err(failure) = self.check_delivered_prefix(expected, polled) {
            panic!("before a Gap: {failure}");
        }
        self.gaps += 1;
        self.open(vfs, prefix, checkpoint_lsn, model.lsn);
    }
}
