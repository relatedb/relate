//! Reference model for WAL operation sequences (ADR-0268), driven by
//! `proptest-state-machine`.
//!
//! The model is a deterministic, in-memory prediction of the three canonical
//! observables of a real [`Wal`] — the current LSN, a digest of the records
//! still resident on disk, and the number of live segment files. A property
//! suite pairs [`WalReferenceModel`] (the pure state machine) with
//! [`WalStateMachineTest`] (the SUT harness over a real `Wal` on a
//! [`MemoryVfs`]); after every transition the harness compares
//! [`canonical_wal_state`] against [`WalModelState::canonical`]. The suite only
//! has to declare the test and pick a sequence length. The lower bound **must**
//! be at least 1: `proptest-state-machine` 0.8 underflows (`max_size - 1`) when
//! it samples a sequence length of 0, so a range that includes 0 panics — the
//! in-tree suite uses `1..=64`:
//!
//! ```ignore
//! mod proptest_support;
//! use proptest_state_machine::ReferenceStateMachine;
//!
//! proptest! {
//!     #![proptest_config(proptest_support::config())]
//!     #[test]
//!     fn wal_state_machine(ref_state in
//!         proptest_support::wal_model::WalReferenceModel::sequential_strategy(1..24_usize))
//!     {
//!         // ... test_sequential(...) as in the proptest-state-machine book
//!     }
//! }
//! ```
//!
//! # The nine transitions
//!
//! | Transition | Real `Wal` API driven | Model effect |
//! | --- | --- | --- |
//! | `AppendCommit(ops)` | [`Wal::append_commit`] (append + sync) | `lsn += 1`, ops recorded |
//! | `AppendMany(n)` | [`Wal::append_commit`] `n` times (single-op commits) | `lsn += n`, ops recorded |
//! | `Follow` | `Wal::open_readonly` (lazily), `poll_follow` + `commit_follow_cursor` until `Idle`, in [`super::follow_model`] | none: the follower is held to the model's commits |
//! | `Sync` | [`Wal::sync`] | none (durability only) |
//! | `Rotate` | [`Wal::rotate`] | `segments += 1` when the segment holds records |
//! | `Checkpoint` | [`Wal::checkpoint_pin`], `checkpoint_with_lsn` (a real publication), [`Wal::recycle`] | closes/recycles closed segments |
//! | `Reload` | [`Wal::open`] over the same VFS | recomputes the open-segment record count |
//! | `PowerCut` | pessimistic power-loss image, reopened | every commit survives; the file layout becomes unknown |
//! | `Killed(step, n)` | `step` with the process killed after `n` mutating calls, then reopened | the step's effect, then a `Reload`; a killed checkpoint leaves the pin at either of two values |
//!
//! **Reachable vs approximated.** `AppendCommit`, `Rotate`, and `Sync` are
//! driven verbatim. `Checkpoint` publishes a real checkpoint through
//! `checkpoint_with_lsn` on the pin the WAL names (an empty `Graph`: the
//! model predicts the WAL, not the snapshot's content), reads the published LSN
//! back with `published_checkpoint_lsn`, and recycles at that pin. The
//! harness holds the published LSN to the model's pin after every transition
//! and to a lower bound on the recovered LSN, and the resident-record digest
//! shows `recycle` never dropped a frame above it. After a power cut the pin
//! is not predictable (the cut can bring a recycled segment back), so the
//! checkpoint there rotates and publishes at the tip. `Reload` reopens the WAL
//! through the public [`Wal::open`] on the *same* `MemoryVfs`, which is exactly
//! what `open_store`/`load_with_wal` do after locating the persisted checkpoint
//! LSN; the harness passes the LSN pinned by the last `Checkpoint`.
//!
//! **A kill inside a step.** `Killed(step, n)` arms `CrashVfs::arm_crash_after`
//! so the process dies inside `step` (a commit append, a sync, a rotation),
//! revives the VFS and reopens the WAL on what the kill left (the Kill image:
//! the page cache survives). The recovered state must be a prefix (INV-DUR-3,
//! suffix loss only): the append's LSN is the one before or the one after, and
//! the digest comparison shows the frame is whole or absent. The model has
//! to be deterministic, so a lost append is retried on the reopened WAL and ends
//! in the state the step would have left. A kill that tore a frame makes the
//! reopen start a fresh segment, and the budget decides whether one is torn, so
//! the file layout is no longer predicted after a kill (like after a cut). The
//! budget is drawn below the step's measured call count, so the process always
//! dies inside the step and the harness asserts it did. The one kill the
//! model drew in an earlier revision is a checkpoint's publication; it is drawn
//! now (see below).
//!
//! **A kill inside a checkpoint.** `Killed(Checkpoint, n)` kills the process
//! in the checkpoint's publication and recycle (the rotation a checkpoint
//! after a cut starts with runs first, unkilled). The manifest's publication
//! is atomic, so the pin the restart finds is either the old one or the new
//! one, and which is decided by the image, not by the model. The model keeps
//! both as candidates; the harness reads the real pin from the recovered store
//! (the way `open_store` locates it), asserts it is one of them, reopens the
//! WAL at it, and holds every later comparison to it. Acknowledged commits
//! and the committed prefix survive either way: the digest above the real pin
//! and the LSN are compared in full, and the layout stays unpredicted.
//!
//! **Not drawn: the relaxed rotation.** The transitions here do not include
//! `Wal::rotate_relaxed`; the crash model's exhaustive and sampled tiers
//! cover it.
//!
//! # Model state
//!
//! The canonical trio — [`WalModelState::lsn`], the committed-op digest, and
//! [`WalModelState::segments`] — is what the suite asserts on. The remaining
//! fields are bookkeeping the five transitions need to stay faithful; they are
//! private and never compared directly.
//!
//! Ops entering the model pass through [`codec_roundtrip`], the same
//! serialize-then-deserialize transform the WAL applies, so the digest is over
//! the *decoded* op form a real `Wal::replay` returns — not the freshly
//! generated one. Without it, `serde_json`'s non-exact float parse would make
//! the two sides digest different bytes for the same float-bearing commit.

use std::sync::Arc;

use proptest::prelude::*;
use proptest::strategy::BoxedStrategy;
use proptest_state_machine::{ReferenceStateMachine, StateMachineTest};
use relate_executor::{Graph, RedoOp};
use relate_storage::{
    checkpoint_with_lsn, published_checkpoint_lsn, MemoryVfs, StoreTarget, Vfs, Wal,
};
use relate_test_support::crash_vfs::{
    crash_image, CrashPolicy, CrashState, CrashVfs, EntryDurability, Persistence,
};

use super::follow_model::{
    many_ops, Delivered, FollowerSut, FOLLOW_BATCH_RECORDS, MAX_APPEND_MANY,
};
use super::{encode_ops, redo_op_sequence, WAL_PREFIX};

/// One step in a modelled WAL run.
#[derive(Clone, Debug)]
pub enum WalTransition {
    /// Append and sync one commit of `ops`.
    AppendCommit(Vec<RedoOp>),
    /// `n` single-op commits, one `append_commit` each: a backlog long enough
    /// (up to [`MAX_APPEND_MANY`]) to need more than one follow poll.
    AppendMany(usize),
    /// The follower polls to `Idle` (see [`super::follow_model`]); no effect
    /// on the writer's state, so the model does not change.
    Follow,
    /// Issue the durability barrier without appending.
    Sync,
    /// Close the open segment so a checkpoint can dump up to its LSN.
    Rotate,
    /// Publish a checkpoint at the pin and recycle the closed segments at or
    /// below it. After a power cut the pin is the tip of the log.
    Checkpoint,
    /// Reopen the WAL over the same VFS at the last pinned checkpoint LSN.
    Reload,
    /// Power is lost: only what the pessimistic image keeps survives, and the
    /// WAL reopens on it at the last pinned checkpoint LSN. Every append is
    /// barriered (`append_commit` syncs), so every commit survives; which
    /// segment files do is not predicted (a recycle is not directory-synced, so
    /// a recycled segment can come back), and the model stops comparing the
    /// layout from here on.
    PowerCut,
    /// Run a step with the process killed after this many mutating calls (a
    /// budget the step may not use up, in which case it completes), then
    /// reopen the WAL as a restart would.
    Killed(KilledStep, usize),
}

/// The steps a kill can interrupt: a reload or a cut is not a step that
/// writes.
#[derive(Clone, Debug)]
pub enum KilledStep {
    /// A commit append and its barrier.
    Append(Vec<RedoOp>),
    /// The durability barrier.
    Sync,
    /// A rotation.
    Rotate,
    /// A checkpoint's publication and recycle.
    Checkpoint,
}

/// The fewest mutating VFS calls each killable step makes (measured from a
/// `CrashVfs` trace by `a_kill_budget_is_always_spent_inside_its_step`). A
/// kill budget is drawn below them, so the process always dies inside the
/// step: the model can then say the layout is unpredicted without knowing the
/// budget. A commit append is three writes and a barrier, a barrier one sync,
/// a rotation (of a segment holding records) four calls, a checkpoint's
/// publication and recycle nine.
pub const APPEND_CALLS: usize = 4;
pub const SYNC_CALLS: usize = 1;
pub const ROTATE_CALLS: usize = 4;
pub const CHECKPOINT_CALLS: usize = 9;

/// A flaw a proof test plants in the reference model, to show the suite
/// notices it. Production runs use [`ModelFlaw::None`] only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelFlaw {
    /// The honest model.
    None,
    /// After a killed checkpoint the model insists the pin advanced.
    PinAlwaysAdvances,
    /// After a killed checkpoint the model insists the pin did not move.
    PinNeverAdvances,
}

/// The policy a cut image is built under: syncing a file persists its entry.
const CUT_POLICY: CrashPolicy = CrashPolicy::pessimistic(EntryDurability::FileSyncPersists);

// This alphabet cannot reach the defects the crash model lists (H1 relaxed
// rotation hole, H3, H5 sub-magic segment, H7 empty segment, H8 hole after a
// restart): it has no relaxed rotation, never writes a frame without its
// barrier, and a `Reload` reopens at the pinned LSN. A defect that does reach
// this model surfaces as a plain divergence, never an allowed one.

/// Canonical, comparable snapshot of a WAL's observable state: the LSN, a
/// digest of the records still resident on disk, and the live segment count.
///
/// [`canonical_wal_state`] produces it from a real `Wal`; [`WalModelState::canonical`]
/// produces it from the model. Equality of the two is the state assertion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CanonicalWalState {
    pub lsn: u64,
    pub op_digest: u64,
    /// The live segment count, or `None` once a power cut made the layout
    /// unpredictable.
    pub segments: Option<usize>,
}

/// Stable 64-bit digest (FNV-1a) over the JSON encoding of `ops`.
///
/// The encoding is the same tagged JSON the WAL itself writes (see the
/// `TaggedRef` encoder in `relate-core`), so equal op sequences always
/// digest equally and the digest is independent of process, run, and Rust
/// toolchain. Call it on ops that have already been through [`codec_roundtrip`]
/// so the model and a real `Wal` digest the same bytes.
pub fn op_digest(ops: &[RedoOp]) -> u64 {
    let bytes = encode_ops(ops);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Mirror the WAL's JSON codec: serialize then deserialize a slice of ops —
/// the exact transform `Wal::append_record` and `scan_seg` apply. A real `Wal`
/// hands `replay` the *decoded* form, and `serde_json`'s float parse is not
/// round-trip exact (a finite `f64` can shift by an ULP), so the model must
/// store the decoded form too; otherwise the two digest different bytes for
/// the same logical op and the state assertion would fail for any commit
/// carrying a float property.
fn codec_roundtrip(ops: &[RedoOp]) -> Vec<RedoOp> {
    let encoded = encode_ops(ops);
    serde_json::from_slice(&encoded).expect("WAL-encoded ops deserialize")
}

/// Whether a kill has run in this sequence. A kill can tear a segment's first
/// frame and leave a segment the reopen starts past (see `follow_model`); a
/// power cut alone is not recorded here. Sticky: the leftover survives later
/// steps and cuts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KillHistory {
    NoKill,
    Killed,
}

/// The live segment-file count of `prefix` under `vfs`: one file per segment.
pub fn segment_count(vfs: &dyn Vfs, prefix: &str) -> usize {
    vfs.list_dir(prefix)
        .expect("WAL directory is listable")
        .iter()
        .filter(|name| name.ends_with(".log"))
        .count()
}

/// Canonical snapshot of a real `Wal`: its LSN, the digest of every redo op the
/// WAL still holds on disk (`replay(0)`), and its live segment count.
///
/// With `layout_known` false (after a power cut) the digest covers only the
/// records above `checkpoint_lsn`, which a recycled segment that came back
/// cannot change, and the segment count is not read.
pub fn canonical_wal_state(
    wal: &Wal,
    vfs: &dyn Vfs,
    prefix: &str,
    layout_known: bool,
    checkpoint_lsn: u64,
) -> CanonicalWalState {
    let from = if layout_known { 0 } else { checkpoint_lsn };
    let ops: Vec<RedoOp> = wal
        .replay(from)
        .expect("WAL replays without error")
        .into_iter()
        .flat_map(|record| record.ops)
        .collect();
    CanonicalWalState {
        lsn: wal.lsn,
        op_digest: op_digest(&ops),
        segments: layout_known.then(|| segment_count(vfs, prefix)),
    }
}

/// Reference-model state. [`WalModelState::lsn`] and
/// [`WalModelState::segments`] are the public observables the suite asserts on
/// (the third of the canonical trio — the op digest — derives from `commits`);
/// the private fields mirror the `Wal` internals the five transitions must
/// predict (record grouping per commit, the open-segment record count, the
/// last rotation LSN, the recycled LSN boundary, and the pinned checkpoint
/// LSN).
#[derive(Clone, Debug)]
pub struct WalModelState {
    /// Highest committed LSN (0 before any append).
    pub lsn: u64,
    /// Live segment files (1 until a rotation with records creates a second).
    pub segments: usize,
    /// Every commit as `(lsn, ops)` in append order — the LSN-tagged source
    /// `ops_on_disk` uses to recompute which records survive a recycle.
    commits: Vec<(u64, Vec<RedoOp>)>,
    /// Records in the open segment, mirroring `Wal::commits`.
    open_commits: u64,
    /// LSN of the most recent rotation (0 before any).
    last_rotate_lsn: u64,
    /// Highest LSN whose records a checkpoint has recycled off disk.
    recycled_upto: u64,
    /// LSN pinned by the most recent checkpoint; the value `Reload` reopens at.
    checkpoint_lsn: u64,
    /// Other pins a killed checkpoint may have left (the new pin, beside
    /// `checkpoint_lsn`, the old one); empty once a checkpoint completes.
    pin_alternatives: Vec<u64>,
    /// False after a power cut: segment files, the replay-from-0 digest and
    /// the closed-segment flag are no longer predicted.
    layout_known: bool,
    /// Whether a `Killed` step has run (sticky).
    kill_history: KillHistory,
}

impl WalModelState {
    /// The empty log: LSN 0, no ops, one segment.
    pub fn empty() -> Self {
        Self {
            lsn: 0,
            segments: 1,
            commits: Vec::new(),
            open_commits: 0,
            last_rotate_lsn: 0,
            recycled_upto: 0,
            checkpoint_lsn: 0,
            pin_alternatives: Vec::new(),
            layout_known: true,
            kill_history: KillHistory::NoKill,
        }
    }

    /// The redo ops the WAL is answerable for: every op committed at an LSN
    /// above the recycled boundary, which is what `Wal::replay(0)` returns while
    /// the layout is known.
    ///
    /// After a power cut the boundary is the checkpoint LSN instead. A recycle
    /// removes segments without a directory sync, so a recycled segment can come
    /// back after power loss and `replay(0)` would return its records too: the
    /// records at or below the pin belong to the snapshot, not to the WAL, and
    /// are not compared. Everything above the pin is still compared in full (a
    /// cut that lost one changes the digest and the LSN), which
    /// `a_power_cut_compares_every_commit_above_the_pin` records.
    fn ops_on_disk(&self, pin: u64) -> Vec<RedoOp> {
        let above = if self.layout_known {
            self.recycled_upto
        } else {
            pin
        };
        self.commits
            .iter()
            .filter(|(lsn, _)| *lsn > above)
            .flat_map(|(_, ops)| ops.iter().cloned())
            .collect()
    }

    /// Record one commit at the next LSN, as the WAL would return it.
    fn push_commit(&mut self, ops: &[RedoOp]) {
        // Store the ops as the WAL codec would return them, so the
        // canonical digest compares like with like across a `Reload`.
        let ops = codec_roundtrip(ops);
        self.lsn += 1;
        self.commits.push((self.lsn, ops));
        self.open_commits += 1;
    }

    /// The highest LSN a checkpoint has recycled out of the log: records at
    /// or below it may be gone from disk (a follower short of it can be
    /// handed a `Gap`).
    pub fn recycled_upto(&self) -> u64 {
        self.recycled_upto
    }

    /// Every commit above `above`, as (LSN, op digest): what a follower
    /// resting at `above` must be handed to reach the tip.
    pub fn commit_digests_above(&self, above: u64) -> Vec<Delivered> {
        self.commits
            .iter()
            .filter(|(lsn, _)| *lsn > above)
            .map(|(lsn, ops)| (*lsn, op_digest(ops)))
            .collect()
    }

    /// `Wal::rotate`: a no-op while the open segment holds no records, and
    /// otherwise closes it and opens a fresh one.
    fn rotate(&mut self) {
        if self.open_commits > 0 {
            self.segments += 1;
            self.open_commits = 0;
            self.last_rotate_lsn = self.lsn;
        }
    }

    /// `Wal::open` recomputes the open segment's record count as the records
    /// above the checkpoint LSN; appends and rotations do not touch the file
    /// layout.
    fn reload(&mut self) {
        self.open_commits = self
            .commits
            .iter()
            .filter(|(lsn, _)| *lsn > self.last_rotate_lsn && *lsn > self.checkpoint_lsn)
            .count() as u64;
    }

    /// The canonical snapshot this state predicts.
    pub fn canonical(&self) -> CanonicalWalState {
        self.canonical_at(self.checkpoint_lsn)
    }

    /// The canonical snapshot with the pin the recovered store really holds,
    /// one of [`WalModelState::pin_candidates`].
    pub fn canonical_at(&self, pin: u64) -> CanonicalWalState {
        CanonicalWalState {
            lsn: self.lsn,
            op_digest: op_digest(&self.ops_on_disk(pin)),
            segments: self.layout_known.then_some(self.segments),
        }
    }

    /// Whether a kill has run in this sequence.
    pub fn kill_history(&self) -> KillHistory {
        self.kill_history
    }

    /// Whether the segment layout is still predicted (no kill or cut yet).
    pub fn layout_known(&self) -> bool {
        self.layout_known
    }

    /// The pins the published checkpoint may hold: exactly one unless a kill
    /// inside a checkpoint left the publication undecided.
    pub fn pin_candidates(&self) -> Vec<u64> {
        let mut pins = vec![self.checkpoint_lsn];
        pins.extend(&self.pin_alternatives);
        pins
    }
}

/// The reference state machine for WAL operation sequences.
pub struct WalReferenceModel;

impl ReferenceStateMachine for WalReferenceModel {
    type State = WalModelState;
    type Transition = WalTransition;

    fn init_state() -> BoxedStrategy<Self::State> {
        Just(WalModelState::empty()).boxed()
    }

    // `sequential_strategy` is deliberately *not* overridden: the trait default
    // is faithful once the size range excludes 0. (A `0` lower bound panics a
    // `proptest-state-machine` 0.8 underflow — `max_size - 1` on an empty
    // sequence — so a caller that must accept 0 should clamp to `1..` before
    // building the range, as the module example does.)

    fn transitions(state: &Self::State) -> BoxedStrategy<Self::Transition> {
        let append = redo_op_sequence().prop_map(WalTransition::AppendCommit);
        // Mostly short runs; a backlog past the follow bound is offered only
        // while the log holds fewer than one bound's worth of records above
        // the recycle point, so a case replays a long log at most once per
        // checkpoint (every transition re-reads the whole log).
        let append_many = if state.lsn - state.recycled_upto < FOLLOW_BATCH_RECORDS as u64 {
            prop_oneof![
                9 => 1..=16usize,
                1 => (FOLLOW_BATCH_RECORDS + 1)..=MAX_APPEND_MANY,
            ]
            .boxed()
        } else {
            (1..=16usize).boxed()
        }
        .prop_map(WalTransition::AppendMany);
        let kill_append = (redo_op_sequence(), 0..APPEND_CALLS)
            .prop_map(|(ops, after)| WalTransition::Killed(KilledStep::Append(ops), after));
        let kill_sync =
            (0..SYNC_CALLS).prop_map(|after| WalTransition::Killed(KilledStep::Sync, after));
        let kill_checkpoint = (0..CHECKPOINT_CALLS)
            .prop_map(|after| WalTransition::Killed(KilledStep::Checkpoint, after));
        if state.layout_known {
            // A rotation of an empty segment is a no-op: no call to kill in.
            let kill_rotate = if state.open_commits > 0 {
                (0..ROTATE_CALLS)
                    .prop_map(|after| WalTransition::Killed(KilledStep::Rotate, after))
                    .boxed()
            } else {
                Just(WalTransition::Rotate).boxed()
            };
            prop_oneof![
                4 => append,
                1 => append_many,
                2 => Just(WalTransition::Follow),
                1 => Just(WalTransition::Rotate),
                1 => Just(WalTransition::Sync),
                1 => Just(WalTransition::Checkpoint),
                1 => Just(WalTransition::Reload),
                1 => Just(WalTransition::PowerCut),
                1 => kill_append,
                1 => kill_sync,
                1 => kill_checkpoint,
                1 => kill_rotate,
            ]
            .boxed()
        } else {
            // No second cut, and no kill inside a rotation: its outcome is
            // visible only in the segment layout, which is no longer predicted.
            prop_oneof![
                4 => append,
                1 => append_many,
                2 => Just(WalTransition::Follow),
                1 => Just(WalTransition::Rotate),
                1 => Just(WalTransition::Sync),
                1 => Just(WalTransition::Checkpoint),
                1 => Just(WalTransition::Reload),
                1 => kill_append,
                1 => kill_sync,
                1 => kill_checkpoint,
            ]
            .boxed()
        }
    }

    fn apply(state: Self::State, transition: &Self::Transition) -> Self::State {
        apply_flawed(state, transition, ModelFlaw::None)
    }
}

/// [`WalReferenceModel::apply`] with `flaw` planted, for the proof tests.
pub fn apply_flawed(
    mut state: WalModelState,
    transition: &WalTransition,
    flaw: ModelFlaw,
) -> WalModelState {
    {
        match transition {
            WalTransition::AppendCommit(ops) => state.push_commit(ops),
            WalTransition::AppendMany(count) => {
                for _ in 0..*count {
                    let ops = many_ops(state.lsn + 1);
                    state.push_commit(&ops);
                }
            }
            WalTransition::Follow => {}
            WalTransition::Sync => {}
            WalTransition::Rotate => state.rotate(),
            WalTransition::Checkpoint if !state.layout_known => {
                state.pin_alternatives.clear();
                // After a cut the latest closed segment is not predicted, so
                // the harness rotates and publishes at the tip: the log holds
                // nothing above the pin once it is recycled.
                state.rotate();
                state.checkpoint_lsn = state.lsn;
                state.recycled_upto = state.lsn;
            }
            WalTransition::Checkpoint => {
                state.pin_alternatives.clear();
                // `checkpoint_pin` reports the latest closed segment's LSN, or
                // the whole log when nothing is closed. `recycle` then drops
                // every closed segment (all of them are at or below the pin),
                // leaving only the open segment on disk. Pin and recycle are
                // coupled: both key off `segments > 1`, so they share a branch.
                if state.segments > 1 {
                    state.checkpoint_lsn = state.last_rotate_lsn;
                    state.recycled_upto = state.last_rotate_lsn;
                    state.segments = 1;
                } else {
                    state.checkpoint_lsn = state.lsn;
                }
            }
            WalTransition::Reload => state.reload(),
            WalTransition::Killed(step, _) => {
                // The step's effect (a lost append is retried by the harness;
                // a rotation the kill may have undone is not predicted, its
                // only observable is the file layout), then the restart.
                match step {
                    KilledStep::Append(ops) => {
                        state =
                            apply_flawed(state, &WalTransition::AppendCommit(ops.clone()), flaw);
                    }
                    KilledStep::Sync | KilledStep::Rotate => {}
                    KilledStep::Checkpoint => {
                        // The publication is atomic: the pin is the old one
                        // or the new one, and the image decides. The new one
                        // is what the completed checkpoint would pin.
                        let old = state.pin_candidates();
                        let done = apply_flawed(state.clone(), &WalTransition::Checkpoint, flaw);
                        let new = done.checkpoint_lsn;
                        match flaw {
                            ModelFlaw::None => {
                                state.checkpoint_lsn = *old.iter().min().expect("a pin");
                                state.pin_alternatives = old
                                    .into_iter()
                                    .chain([new])
                                    .filter(|pin| *pin != state.checkpoint_lsn)
                                    .collect();
                            }
                            ModelFlaw::PinAlwaysAdvances => {
                                state.checkpoint_lsn = new;
                                state.pin_alternatives.clear();
                            }
                            ModelFlaw::PinNeverAdvances => {}
                        }
                    }
                }
                state.reload();
                // A torn frame makes the reopen start a fresh segment, and
                // whether the kill tore one depends on the budget: the file
                // layout is no longer predicted, like after a cut. The kill
                // always fires (the budget is below the step's call count).
                state.layout_known = false;
                state.kill_history = KillHistory::Killed;
            }
            WalTransition::PowerCut => {
                // Every commit was barriered, so none is lost; the layout is.
                state.layout_known = false;
            }
        }
        state
    }
}

/// The system under test: a real `Wal` on a private [`MemoryVfs`], plus the
/// LSN the next `Reload` reopens at.
pub struct WalSut {
    crash: Arc<CrashVfs>,
    vfs: Arc<dyn Vfs>,
    /// The store the checkpoints publish into: the same disk the `Wal` writes.
    target: StoreTarget,
    prefix: String,
    checkpoint_lsn: u64,
    /// Whether a kill or a cut made the segment layout unpredicted.
    layout_lost: bool,
    wal: Wal,
    /// The read-only follower beside the writer (see `follow_model`).
    pub follower: FollowerSut,
}

/// Open a fresh memory-backed WAL for a model run.
pub fn init_wal_sut() -> WalSut {
    let crash = CrashVfs::over(Arc::new(MemoryVfs::new()), true);
    let vfs: Arc<dyn Vfs> = Arc::clone(&crash) as _;
    let wal = Wal::open(Arc::clone(&vfs), WAL_PREFIX, 0).expect("open fresh memory WAL");
    WalSut {
        target: store_target(&vfs),
        crash,
        vfs,
        prefix: WAL_PREFIX.to_string(),
        checkpoint_lsn: 0,
        layout_lost: false,
        wal,
        follower: FollowerSut::default(),
    }
}

fn store_target(vfs: &Arc<dyn Vfs>) -> StoreTarget {
    StoreTarget::from_vfs(Arc::clone(vfs))
}

impl WalSut {
    /// Reopen the WAL over the current disk at the last pinned checkpoint LSN.
    fn reopen(&mut self) {
        self.wal = Wal::open(Arc::clone(&self.vfs), &self.prefix, self.checkpoint_lsn)
            .expect("reopen WAL over the same VFS");
    }

    /// The pin a checkpoint publishes at: the latest closed segment's LSN while
    /// the layout is predicted, else the tip after a rotation.
    fn checkpoint_pin(&mut self) -> u64 {
        if self.layout_lost {
            self.wal
                .rotate()
                .expect("rotate on a memory WAL never fails");
            self.wal.lsn
        } else {
            self.wal.checkpoint_pin().0
        }
    }

    /// Publish a checkpoint at `pin`, read the published LSN back, and
    /// recycle at it.
    fn publish_and_recycle(&mut self, pin: u64) {
        checkpoint_with_lsn(&self.target, &Graph::default(), pin, None)
            .expect("checkpoint publication on a memory store");
        assert_eq!(
            published_checkpoint_lsn(&self.target).expect("the published LSN reads back"),
            pin,
            "the published checkpoint LSN is not the pin it was published at"
        );
        self.wal.recycle(pin).expect("recycle never fails");
        self.checkpoint_lsn = pin;
    }

    /// Run `step` with the process killed after `after` mutating calls, then
    /// restart on what the kill left. `post` is the model's state after the
    /// step.
    fn killed(&mut self, step: KilledStep, after: usize, post: &WalModelState) {
        let before = self.wal.lsn;
        // A checkpoint after a kill or a cut rotates first, outside the
        // kill, and pins the tip, as the plain step does; only the
        // publication and the recycle are drawn.
        let pin = matches!(step, KilledStep::Checkpoint).then(|| self.checkpoint_pin());
        self.crash.arm_crash_after(after);
        let (lsn, outcome) = match &step {
            KilledStep::Append(ops) => (post.lsn, self.wal.append_commit(post.lsn, ops)),
            KilledStep::Sync => (before, self.wal.sync()),
            KilledStep::Rotate => (before, self.wal.rotate().map(|_| 0)),
            KilledStep::Checkpoint => {
                let pin = pin.expect("a killed checkpoint has its pin");
                let done = checkpoint_with_lsn(&self.target, &Graph::default(), pin, None)
                    .and_then(|_| self.wal.recycle(pin));
                (before, done.map(|_| 0))
            }
        };
        let killed = self.crash.state() == CrashState::Dead;
        self.crash.revive();
        assert!(killed, "kill budget {after} outlived the step: {outcome:?}");
        if matches!(step, KilledStep::Checkpoint) {
            // The restart locates the persisted pin the way `open_store`
            // does; the publication is atomic, so it is the old pin or the new.
            self.checkpoint_lsn = published_checkpoint_lsn(&self.target)
                .expect("the published LSN reads after the kill");
            assert!(
                post.pin_candidates().contains(&self.checkpoint_lsn),
                "a kill inside a checkpoint left pin {}, not one of {:?}",
                self.checkpoint_lsn,
                post.pin_candidates()
            );
        }
        self.reopen();
        self.layout_lost = true;
        match step {
            KilledStep::Append(ops) => {
                // Suffix loss only: the commit is whole (the digest check
                // shows its ops) or absent, never half there.
                assert!(
                    self.wal.lsn == before || self.wal.lsn == lsn,
                    "a kill recovered LSN {} from {before}: more than the one in flight",
                    self.wal.lsn
                );
                if self.wal.lsn == before {
                    self.wal
                        .append_commit(lsn, &ops)
                        .expect("the lost commit is retried");
                }
            }
            KilledStep::Sync => {
                assert_eq!(self.wal.lsn, before, "a kill inside a sync moved the LSN")
            }
            KilledStep::Rotate => {
                assert_eq!(
                    self.wal.lsn, before,
                    "a kill inside a rotation moved the LSN"
                );
            }
            KilledStep::Checkpoint => {
                assert_eq!(
                    self.wal.lsn, before,
                    "a kill inside a checkpoint moved the LSN"
                );
            }
        }
    }
}

/// The state-machine test wiring a [`WalReferenceModel`] to a real `Wal`.
pub struct WalStateMachineTest;

impl StateMachineTest for WalStateMachineTest {
    type SystemUnderTest = WalSut;
    type Reference = WalReferenceModel;

    fn init_test(_ref_state: &WalModelState) -> Self::SystemUnderTest {
        init_wal_sut()
    }

    fn apply(
        mut sut: Self::SystemUnderTest,
        ref_state: &WalModelState,
        transition: WalTransition,
    ) -> Self::SystemUnderTest {
        match transition {
            WalTransition::AppendCommit(ops) => {
                // The post-transition LSN is the strictly-increasing commit
                // timestamp the WAL requires; it is > 0 and < u64::MAX by
                // construction.
                sut.wal
                    .append_commit(ref_state.lsn, &ops)
                    .expect("append_commit on a memory WAL never fails");
            }
            WalTransition::AppendMany(count) => {
                let first = ref_state.lsn - count as u64 + 1;
                for lsn in first..=ref_state.lsn {
                    sut.wal
                        .append_commit(lsn, &many_ops(lsn))
                        .expect("append_commit on a memory WAL never fails");
                }
            }
            WalTransition::Follow => {
                let (prefix, checkpoint_lsn) = (sut.prefix.clone(), sut.checkpoint_lsn);
                sut.follower
                    .follow(&sut.vfs, &prefix, checkpoint_lsn, ref_state);
            }
            WalTransition::Sync => {
                sut.wal.sync().expect("sync on a memory WAL never fails");
            }
            WalTransition::Rotate => {
                sut.wal
                    .rotate()
                    .expect("rotate on a memory WAL never fails");
            }
            WalTransition::Checkpoint => {
                let pin = sut.checkpoint_pin();
                sut.publish_and_recycle(pin);
            }
            WalTransition::Killed(step, after) => sut.killed(step, after, ref_state),
            WalTransition::Reload => sut.reopen(),
            WalTransition::PowerCut => {
                let trace = sut.crash.trace();
                let image = crash_image(&trace, trace.len(), &Persistence::PowerLoss, &CUT_POLICY)
                    .expect("power-cut image");
                // The handle dies with the process; reopen on the image.
                let crash = CrashVfs::over_image(&image, true).expect("the image seeds a disk");
                sut.vfs = Arc::clone(&crash) as _;
                sut.crash = crash;
                sut.target = store_target(&sut.vfs);
                sut.layout_lost = true;
                sut.follower.restart();
                sut.reopen();
            }
        }
        sut
    }

    fn check_invariants(sut: &Self::SystemUnderTest, ref_state: &WalModelState) {
        sut.follower.check_unmoved();
        // The published checkpoint is the last pin (one of two after a kill
        // inside a checkpoint), and a lower bound on what the log recovers to.
        let published = published_checkpoint_lsn(&sut.target).expect("the published LSN reads");
        assert!(
            ref_state.pin_candidates().contains(&published),
            "the published checkpoint LSN {published} is not the model's pin {:?}",
            ref_state.pin_candidates()
        );
        let actual = canonical_wal_state(
            &sut.wal,
            &*sut.vfs,
            &sut.prefix,
            ref_state.layout_known(),
            published,
        );
        let expected = ref_state.canonical_at(published);
        assert_eq!(
            actual, expected,
            "WAL canonical state diverged from the reference model"
        );
        assert!(
            published <= sut.wal.lsn,
            "the published checkpoint {published} is above the recovered LSN {}",
            sut.wal.lsn
        );
        if ref_state.layout_known() {
            assert_eq!(
                sut.wal.has_closed_segments(),
                ref_state.segments > 1,
                "closed-segment flag disagrees with the model's segment count"
            );
        }
    }
}

// Sanity tests removed: this module is included by every storage integration
// binary, so a `#[cfg(test)] mod` here compiles once per binary and Rust
// integration-test targets cannot be gated per-target. The float / Rotate /
// Checkpoint / Reload paths they covered are exercised by the
// `wal_state_machine_proptest` suite's 256-case `prop_state_machine!` run
// (ADR-0268).
