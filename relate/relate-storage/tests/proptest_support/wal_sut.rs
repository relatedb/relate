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
    crash_image, CrashPolicy, CrashState, CrashVfs, EntryDurability, Persistence,
};

use super::follow_model::{many_ops, FollowerSut};
use super::wal_model::{
    canonical_wal_state, KilledStep, WalModelState, WalReferenceModel, WalTransition,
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
