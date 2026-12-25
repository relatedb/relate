//! Reference model for WAL operation sequences (ADR-0268), driven by
//! `proptest-state-machine`.
//!
//! The model is a deterministic, in-memory prediction of the three canonical
//! observables of a real [`Wal`] — the current LSN, a digest of the records
//! still resident on disk, and the number of live segment files. A property
//! suite pairs [`WalReferenceModel`] (the pure state machine) with
//! [`super::wal_sut::WalStateMachineTest`] (the SUT harness over a real `Wal` on a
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
//! # The eleven transitions
//!
//! | Transition | Real `Wal` API driven | Model effect |
//! | --- | --- | --- |
//! | `AppendCommit(ops)` | [`Wal::append_commit`] (append + sync) | `lsn += 1`, ops recorded |
//! | `AppendMany(n)` | [`Wal::append_commit`] `n` times (single-op commits) | `lsn += n`, ops recorded |
//! | `Follow` | `Wal::open_readonly` (lazily), `poll_follow` + `commit_follow_cursor` until `Idle`, in [`super::follow_model`] | none: the follower is held to the model's commits |
//! | `Sync` | [`Wal::sync`] | none (durability only) |
//! | `Rotate` | [`Wal::rotate`] | `segments += 1` when the segment holds records |
//! | `RotateRelaxed` | [`Wal::rotate_relaxed`] (no barrier on either segment; the Snapshot-mode rotation) | same as `Rotate` |
//! | `Checkpoint` | [`Wal::checkpoint_pin`], `checkpoint_with_lsn` (a real publication), [`Wal::recycle`] | closes/recycles closed segments |
//! | `Reload` | [`Wal::open`] over the same VFS | recomputes the open-segment record count |
//! | `PowerCut` | pessimistic power-loss image, reopened | every commit survives; the file layout becomes unknown |
//! | `Killed(step, n)` | `step` with the process killed after `n` mutating calls, then reopened | the step's effect, then a `Reload`; a killed checkpoint leaves the pin at either of two values |
//! | `KilledOpen(n)` | [`Wal::open`] with the process killed after `n` mutating calls, then opened again | a `Reload`; the layout becomes unknown |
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
//! **The relaxed rotation.** `RotateRelaxed` drives `Wal::rotate_relaxed`:
//! the old segment gets no barrier and the new segment's magic and directory
//! entry are not synced (ADR-1011). With no crash the canonical state it
//! leaves is a `Rotate`'s, so the model predicts the same effect; what it adds
//! is the interleavings: a relaxed rotation followed by an append, a sync, a
//! checkpoint, a reload, a power cut or a kill (`Killed(RotateRelaxed, n)`
//! kills inside the rotation itself), each held to the model. A commit is
//! barriered by its own `AppendCommit` before any rotation, so the commits in
//! the closed segment survive a cut; the model predicts that, and the proof
//! tests plant a model that predicts their loss. The file layout is not
//! predicted after a cut or a kill, as for `Rotate`.
//!
//! **A kill inside the recovery open.** `Killed(step, n)` reopens the WAL on
//! what the kill left, but never kills that reopen. `KilledOpen(n)` does: the
//! open that repairs a torn tail (trims it, starts a fresh segment) dies after
//! `n` mutating calls, the VFS revives and the WAL opens again. The open is a
//! fixpoint (a repair is idempotent, and a crash half-way loses nothing a
//! clean open would keep), so the second open must give what a clean open of
//! the same disk gives: the harness opens a twin of the disk once, uncut, and
//! holds the LSN, the resident-record digest and the segment count of the
//! killed-then-reopened WAL to it, and the model predicts a `Reload`. It is
//! drawn only once a kill or a cut left something to repair. Unlike a kill
//! inside a step, the budget may outlive the open (a disk with nothing to
//! repair needs one call), so the harness counts the kills that did fire instead of asserting
//! one did; the census test in the suite floors that count.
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

use proptest::prelude::*;
use proptest::strategy::BoxedStrategy;
use proptest_state_machine::ReferenceStateMachine;
use relate_executor::RedoOp;
use relate_storage::{Vfs, Wal};

use super::follow_model::{Delivered, FOLLOW_BATCH_RECORDS};
use super::{encode_ops, redo_op_sequence};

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
    /// [`Wal::rotate_relaxed`]: the same close, with no durability barrier on
    /// either segment. Any later barrier covers the closed segment.
    RotateRelaxed,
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
    /// [`Wal::open`] with the process killed after this many mutating calls
    /// (a budget the open may not use up: it makes few calls on a disk with nothing to repair), then
    /// open again as a restart would. Drawn after a kill or a cut only.
    KilledOpen(usize),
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
    /// A relaxed rotation (no barrier, no magic sync).
    RotateRelaxed,
    /// A checkpoint's publication and recycle.
    Checkpoint,
}

/// The fewest mutating VFS calls each killable step makes (measured from a
/// `CrashVfs` trace by `a_kill_budget_is_always_spent_inside_its_step`). A
/// kill budget is drawn below them, so the process always dies inside the
/// step: the model can then say the layout is unpredicted without knowing the
/// budget. A commit append is three writes and a barrier, a barrier one sync,
/// a rotation (of a segment holding records) four calls, a relaxed
/// rotation (no barrier, no magic sync) two, a checkpoint's publication and
/// recycle nine.
pub const APPEND_CALLS: usize = 4;
pub const SYNC_CALLS: usize = 1;
pub const ROTATE_CALLS: usize = 4;
pub const ROTATE_RELAXED_CALLS: usize = 2;
pub const CHECKPOINT_CALLS: usize = 9;

/// The most mutating VFS calls an open of a disk the state machine builds
/// was measured making: trim a torn tail, one barrier per closed segment a
/// relaxed rotation left unsynced, then start the fresh active segment with
/// its magic and a directory sync. 21 is the most any open reached over 100
/// pinned-seed runs of the suite; the measuring test
/// (`an_open_makes_at_most_open_calls_mutating_calls`) reaches it with a chain
/// of nine relaxed segments and a torn append (an open of a longer chain makes
/// one call more per segment, past any budget drawn). A `KilledOpen` budget is
/// drawn below it, so it is often not spent; a clean disk makes one call.
pub const OPEN_CALLS: usize = 21;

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
    /// The model gives the relaxed rotation no new segment (it predicts the
    /// segment count a rotation that did nothing would leave).
    RelaxedRotationAddsNoSegment,
    /// The model treats the relaxed rotation's closed segment as unsynced
    /// (the commits in it are predicted lost by the next power cut), though
    /// each was barriered by its own append.
    RelaxedClosedSegmentLostOnCut,
    /// The model predicts a kill inside the open loses the last commit
    /// (a fixpoint that is not one: the second open keeps it).
    KilledOpenLosesLastCommit,
}

/// Which rotation closed the log's latest segment: a relaxed one leaves the
/// closed segment without its own barrier (only the proof flaws read it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rotation {
    Barriered,
    Relaxed,
}

// The defects the crash model lists (H3, H5 sub-magic segment, H7 empty
// segment, H8 hole after a restart) still need frames written without their
// barrier, which this alphabet never does (every append is barriered), and a
// `Reload` reopens at the pinned LSN. The relaxed rotation (H1) is drawn.
// A defect that does reach this model surfaces as a plain divergence, never an
// allowed one.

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
    /// Which rotation made `last_rotate_lsn`.
    last_rotation: Rotation,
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
            last_rotation: Rotation::Barriered,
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
    /// `Wal::rotate_relaxed` leaves the same canonical state.
    fn rotate(&mut self, kind: Rotation) {
        if self.open_commits > 0 {
            self.segments += 1;
            self.open_commits = 0;
            self.last_rotate_lsn = self.lsn;
            self.last_rotation = kind;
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
            let kill_rotate_relaxed = if state.open_commits > 0 {
                (0..ROTATE_RELAXED_CALLS)
                    .prop_map(|after| WalTransition::Killed(KilledStep::RotateRelaxed, after))
                    .boxed()
            } else {
                Just(WalTransition::RotateRelaxed).boxed()
            };
            prop_oneof![
                4 => append,
                1 => append_many,
                2 => Just(WalTransition::Follow),
                1 => Just(WalTransition::Rotate),
                1 => Just(WalTransition::RotateRelaxed),
                1 => Just(WalTransition::Sync),
                1 => Just(WalTransition::Checkpoint),
                1 => Just(WalTransition::Reload),
                1 => Just(WalTransition::PowerCut),
                1 => kill_append,
                1 => kill_sync,
                1 => kill_checkpoint,
                1 => kill_rotate,
                1 => kill_rotate_relaxed,
            ]
            .boxed()
        } else {
            // No second cut, and no kill inside a rotation: its outcome is
            // visible only in the segment layout, which is no longer predicted.
            // A kill inside the open is drawn here only: after a kill or a
            // cut there is something to repair.
            let kill_open = (0..OPEN_CALLS).prop_map(WalTransition::KilledOpen);
            prop_oneof![
                4 => append,
                1 => append_many,
                2 => Just(WalTransition::Follow),
                1 => Just(WalTransition::Rotate),
                1 => Just(WalTransition::RotateRelaxed),
                1 => Just(WalTransition::Sync),
                1 => Just(WalTransition::Checkpoint),
                1 => Just(WalTransition::Reload),
                1 => kill_append,
                1 => kill_sync,
                1 => kill_checkpoint,
                1 => kill_open,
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
        WalTransition::Rotate => state.rotate(Rotation::Barriered),
        WalTransition::RotateRelaxed => {
            let before = state.segments;
            state.rotate(Rotation::Relaxed);
            if flaw == ModelFlaw::RelaxedRotationAddsNoSegment {
                state.segments = before;
            }
        }
        WalTransition::Checkpoint if !state.layout_known => {
            state.pin_alternatives.clear();
            // After a cut the latest closed segment is not predicted, so
            // the harness rotates and publishes at the tip: the log holds
            // nothing above the pin once it is recycled.
            state.rotate(Rotation::Barriered);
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
                    state = apply_flawed(state, &WalTransition::AppendCommit(ops.clone()), flaw);
                }
                KilledStep::Sync | KilledStep::Rotate | KilledStep::RotateRelaxed => {}
                KilledStep::Checkpoint => {
                    // The publication is atomic: the pin is the old one
                    // or the new one, and the image decides. The new one
                    // is what the completed checkpoint would pin.
                    let old = state.pin_candidates();
                    let done = apply_flawed(state.clone(), &WalTransition::Checkpoint, flaw);
                    let new = done.checkpoint_lsn;
                    match flaw {
                        ModelFlaw::None
                        | ModelFlaw::RelaxedRotationAddsNoSegment
                        | ModelFlaw::RelaxedClosedSegmentLostOnCut
                        | ModelFlaw::KilledOpenLosesLastCommit => {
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
        WalTransition::KilledOpen(_) => {
            // The open is a fixpoint: the second open gives what a clean
            // `Reload` gives, whatever the kill left.
            if flaw == ModelFlaw::KilledOpenLosesLastCommit {
                state.commits.pop();
                state.lsn = state.commits.last().map_or(0, |(lsn, _)| *lsn);
            }
            state.reload();
            state.layout_known = false;
        }
        WalTransition::PowerCut => {
            // Every commit was barriered, so none is lost; the layout is.
            if flaw == ModelFlaw::RelaxedClosedSegmentLostOnCut
                && state.last_rotation == Rotation::Relaxed
            {
                let closed = state.last_rotate_lsn;
                state.commits.retain(|(lsn, _)| *lsn > closed);
            }
            state.layout_known = false;
        }
    }
    state
}

// Sanity tests removed: this module is included by every storage integration
// binary, so a `#[cfg(test)] mod` here compiles once per binary and Rust
// integration-test targets cannot be gated per-target. The float / Rotate /
// Checkpoint / Reload paths they covered are exercised by the
// `wal_state_machine_proptest` suite's 256-case `prop_state_machine!` run
// (ADR-0268).
