//! The system under test for the WAL state machine (ADR-0268): a real `Wal`
//! on a crash-injecting VFS, the transition driver [`WalStateMachineTest`],
//! and the kill harness, split from [`super::wal_model`] (the pure reference
//! model) so neither file grows past the size cap.

use std::sync::Arc;

use proptest_state_machine::StateMachineTest;
use relate_executor::Graph;
use relate_storage::{
    checkpoint_with_lsn, published_checkpoint_lsn, MemoryVfs, StoreTarget, Vfs, Wal,
};
use relate_test_support::crash_vfs::{
    crash_image, CrashImage, CrashPolicy, CrashState, CrashVfs, EntryDurability, Persistence,
};

use super::follow_model::FollowerSut;
use super::open_pins::{run_killed_open, KilledOpenRun, LayoutVerdict, LitterVerdict, OpenVerdict};
use super::wal_model::{
    canonical_wal_state, many_ops, KilledStep, WalModelState, WalReferenceModel, WalTransition,
    OPEN_CALLS,
};
use super::WAL_PREFIX;

/// The policy a cut image is built under: syncing a file persists its entry.
const CUT_POLICY: CrashPolicy = CrashPolicy::pessimistic(EntryDurability::FileSyncPersists);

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
    /// The kills inside a recovery open this run drew, and how many fired.
    pub open_kills: OpenKills,
    /// The disk the last kill or cut left, before any open repaired it.
    pre_repair: Option<PreRepair>,
}

/// A disk a kill or a power cut left, as the restart finds it, and the
/// checkpoint LSN that restart opens it at.
#[derive(Clone)]
struct PreRepair {
    image: CrashImage,
    checkpoint_lsn: u64,
}

/// What the `KilledOpen` steps of a run did: the budget is not always spent
/// (an open of a disk with little to repair makes few calls), so a run reports
/// how often, and at which budget, the process really died inside the open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpenKills {
    /// `KilledOpen` steps run.
    pub drawn: usize,
    /// Of those, the opens the kill interrupted.
    pub fired: usize,
    /// The fired kills by budget `n` (the process dies at call `n + 1`).
    pub fired_by_budget: [usize; OPEN_CALLS],
    /// The fired kills by the mutating calls the same open makes when it is
    /// not killed (index = calls; the last slot also holds any larger count).
    pub fired_by_open_calls: [usize; OPEN_CALLS + 1],
    /// The most mutating calls any measured open of a disk made.
    pub max_open_calls: usize,
    /// The fired kills whose open had a torn tail to repair.
    pub fired_repairing: usize,
    /// The fired kills the layout pin permitted (one segment short).
    pub layout_pins: usize,
    /// The fired kills the litter pin permitted (a leftover temporary file).
    pub litter_pins: usize,
}

impl OpenKills {
    /// The fired kills with a budget of at least one: the process dies at
    /// call two or later, so the open it interrupted made more than one call.
    pub fn fired_beyond_first_call(&self) -> usize {
        self.fired_by_budget[1..].iter().sum()
    }

    /// Fold another run's tally into this one.
    pub fn absorb(&mut self, other: &Self) {
        self.drawn += other.drawn;
        self.fired += other.fired;
        for (mine, theirs) in self.fired_by_budget.iter_mut().zip(other.fired_by_budget) {
            *mine += theirs;
        }
        for (mine, theirs) in self
            .fired_by_open_calls
            .iter_mut()
            .zip(other.fired_by_open_calls)
        {
            *mine += theirs;
        }
        self.max_open_calls = self.max_open_calls.max(other.max_open_calls);
        self.fired_repairing += other.fired_repairing;
        self.layout_pins += other.layout_pins;
        self.litter_pins += other.litter_pins;
    }

    fn record(&mut self, after: usize, run: &KilledOpenRun) {
        self.drawn += 1;
        self.max_open_calls = self.max_open_calls.max(run.open_calls);
        if run.fired {
            self.fired += 1;
            self.fired_repairing += usize::from(run.repairing);
            self.fired_by_budget[after.min(OPEN_CALLS - 1)] += 1;
            self.fired_by_open_calls[run.open_calls.min(OPEN_CALLS)] += 1;
        }
        if let Ok(OpenVerdict { layout, litter }) = run.verdict {
            self.layout_pins += usize::from(layout == LayoutVerdict::PinnedShortfall);
            self.litter_pins += usize::from(matches!(litter, LitterVerdict::PinnedTmp { .. }));
        }
    }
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
        open_kills: OpenKills::default(),
        pre_repair: None,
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

    /// The disk the process dies on, as a restart finds it: the Kill image of
    /// the trace so far, at the checkpoint LSN the restart opens at.
    fn kill_image(&self) -> PreRepair {
        let trace = self.crash.trace();
        PreRepair {
            image: crash_image(&trace, trace.len(), &Persistence::Kill, &CUT_POLICY)
                .expect("kill image of the disk"),
            checkpoint_lsn: self.checkpoint_lsn,
        }
    }

    /// Open the WAL with the process killed after `after` mutating calls, on
    /// a twin of the disk the last kill or cut left before any open repaired
    /// it (the current disk's kill image when none ran yet), restart, and
    /// open again. The second open must give what a clean open of another
    /// copy of the same disk gives, read in full (replay from 0, the live
    /// segment count), up to the two pinned defects (`open_pins`). The budget may outlive the open: the run counts the
    /// kills that fired, by budget and by the open's call count.
    ///
    /// The image is a snapshot, so a later append, reload or checkpoint on
    /// the live disk cannot change what this checks: the property is "a killed
    /// open of the image the kill left, then an open, equals a clean open of
    /// that image", independent of any later step. It stays recorded until
    /// the next kill or cut replaces it, so several budgets are tried on one
    /// repairing disk. The live WAL takes a plain reopen, as `Reload` does,
    /// which is what the model predicts.
    ///
    /// The layout pin (REL8-4373) lets the killed twin hold one segment fewer
    /// than a clean open. Nothing after it compares a segment count against
    /// the model: a `KilledOpen` is drawn only once the layout is unknown, and
    /// the model's `layout_known` never turns true again after a kill or a cut,
    /// so `canonical_wal_state` carries no count (`segments: None`) from then
    /// on, and the live WAL, which this step reopens plainly, is never the
    /// shortfall disk. The LSN and the digest stay compared at every step; the
    /// follow-on control in `wal_open_kill/pins.rs` runs the shortfall disk
    /// itself through appends, a rotation and a power cut.
    fn killed_open(&mut self, after: usize) {
        let PreRepair {
            image,
            checkpoint_lsn,
        } = self.pre_repair.clone().unwrap_or_else(|| self.kill_image());
        let run = run_killed_open(&image, &self.prefix, checkpoint_lsn, after);
        self.open_kills.record(after, &run);
        if let Err(divergence) = &run.verdict {
            panic!(
                "a kill after {after} calls (fired: {}, the open makes {}) inside the open: {divergence}",
                run.fired, run.open_calls
            );
        }
        self.layout_lost = true;
        self.reopen();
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
            KilledStep::RotateRelaxed => (before, self.wal.rotate_relaxed().map(|_| 0)),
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
        self.pre_repair = Some(self.kill_image());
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
            KilledStep::Rotate | KilledStep::RotateRelaxed => {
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
            WalTransition::RotateRelaxed => {
                sut.wal
                    .rotate_relaxed()
                    .expect("rotate_relaxed on a memory WAL never fails");
            }
            WalTransition::Checkpoint => {
                let pin = sut.checkpoint_pin();
                sut.publish_and_recycle(pin);
            }
            WalTransition::Killed(step, after) => sut.killed(step, after, ref_state),
            WalTransition::KilledOpen(after) => sut.killed_open(after),
            WalTransition::Reload => sut.reopen(),
            WalTransition::PowerCut => {
                let trace = sut.crash.trace();
                let image = crash_image(&trace, trace.len(), &Persistence::PowerLoss, &CUT_POLICY)
                    .expect("power-cut image");
                // The handle dies with the process; reopen on the image.
                let crash = CrashVfs::over_image(&image, true).expect("the image seeds a disk");
                sut.pre_repair = Some(PreRepair {
                    image,
                    checkpoint_lsn: sut.checkpoint_lsn,
                });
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
