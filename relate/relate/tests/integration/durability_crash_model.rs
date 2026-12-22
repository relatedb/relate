//! A crash model of the whole `Database` over the durability modes
//! (ADR-0966, ADR-0985).
//!
//! The storage crate's crash model drives a bare WAL. This one drives
//! `relate::Database` over a `CrashVfs` through the real commit, checkpoint
//! and open paths, and judges every reopen against what the mode promises.
//!
//! # Workload and oracle
//!
//! Commit `i` is `CREATE (:C {seq: i})` (`seq` unique, never reused); a batch
//! of 2 to 4 is one `UNWIND` transaction. After every reopen the rows
//! `MATCH (n:C) RETURN n.seq ORDER BY n.seq` must (a) be a prefix of the
//! attempted commit order that ends on a commit boundary, (b) number at least
//! the floor and (c) at most the ceiling; the rows then become the history.
//!
//! | Step | floor | ceiling |
//! | --- | --- | --- |
//! | `Restart` (leak, reopen) | every acknowledged commit, all modes | acknowledged |
//! | `KillInCommit` | acknowledged | acknowledged plus the in-doubt commit |
//! | `KillInCheckpoint` | acknowledged | acknowledged |
//! | `PowerCut` | by mode, from the trace (see `oracle`); a memory disk leaves nothing | acknowledged |
//!
//! The power-cut floor: `Full` every acknowledged commit; `EverySecond` the
//! commits whose WAL writes a `Barrier` or `FileSync` followed, or a
//! completed checkpoint covered; `Snapshot` the completed checkpoints; the
//! memory VFS none. A restart or kill in a relaxed mode does not raise the
//! base the cut image was seeded with. In `Full` the trace is also audited:
//! each acknowledged commit's last WAL write is barriered before its `ack`.
//!
//! # Caveat: observed barriers
//!
//! The `EverySecond` floor comes from barriers the trace shows, so a barrier
//! that never ran only lowers the floor and cannot fail the model. That is
//! why `everysecond_timer_barriers_an_acked_commit` exists: it waits for the
//! timer's barrier and then cuts the power. Making the timer deterministic
//! would need an `OpenOptions` interval or a `Database::sync_wal_now`, a
//! public-API change that needs its own ADR and is not part of this test.
//!
//! # Determinism and tiers
//!
//! Single-threaded, a memory disk, a fixed proptest seed (`PROPTEST_RNG_SEED`
//! rotates it) and 32 cases per mode (`PROPTEST_CASES`). Only the
//! `EverySecond` timer reads the clock: a timer barrier or directory sync
//! spends `arm_crash_after` budget, so a shrunk `EverySecond` replay may land
//! on another call; the verdict stays sound because the oracle reads the
//! trace. After the last step, when it is a commit or a checkpoint, every
//! crash point inside it is cut under both persistence policies and the
//! recovered rows judged. The nightly tier adds `PROPTEST_CASES=512`, a
//! rotated seed and `RELATE_DB_CRASH_DEEP=1`, which also enumerates torn
//! writes and directory orders:
//! `RELATE_DB_CRASH_DEEP=1 PROPTEST_CASES=512 PROPTEST_RNG_SEED=$RANDOM
//! cargo test -p relate --test integration durability_crash_model`.
//!
//! # What it cannot see
//!
//! Concurrency (one driver thread, group commit of one), a checkpoint racing
//! commits (ADR-0643), `.rl` bundles (no seam below the VFS), the Markdown
//! and structured codecs (default codec only), native directories (memory
//! disk only), followers, the real one-second `EverySecond` window, and
//! writes reordered within one sync window.

mod expected;
mod oracle;
mod settle;

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use proptest::prelude::*;
use proptest::test_runner::{Config, RngSeed, TestError, TestRunner};
use relate::{Database, DurabilityMode, OpenOptions};
use relate_storage::MemoryVfs;
use relate_test_support::crash_vfs::{
    crash_image, crash_points, persistence_choices, Annotation, CrashImage, CrashPolicy,
    CrashState, CrashVfs, EntryDurability, Persistence, PersistenceBound, VfsEvent,
};

use expected::DB_EXPECTED_FAILURES;
use oracle::{fingerprint, read_rows, Check, Expect, Source, Violation};
use settle::{codec, wal_prefix};

/// The seed every pull-request run draws from.
const PINNED_SEED: u64 = 0x0db_c4a5;

/// The durability modes the model runs, and the memory disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Full,
    EverySecond,
    Snapshot,
    /// `Full` over a VFS that reports itself non-durable.
    Memory,
}

impl Mode {
    const ALL: [Mode; 4] = [Mode::Full, Mode::EverySecond, Mode::Snapshot, Mode::Memory];

    fn durable(self) -> bool {
        self != Mode::Memory
    }

    /// Whether a commit's measured call count is exact in this mode: the
    /// `EverySecond` timer's barrier can spend kill budget early.
    fn kill_budget_is_exact(self) -> bool {
        match self {
            Mode::Full | Mode::Snapshot | Mode::Memory => true,
            Mode::EverySecond => false,
        }
    }

    fn options(self) -> OpenOptions {
        let durability_mode = match self {
            Mode::Full | Mode::Memory => DurabilityMode::Full,
            Mode::EverySecond => DurabilityMode::EverySecond,
            Mode::Snapshot => DurabilityMode::Snapshot,
        };
        OpenOptions {
            checkpoint_interval: Some(Duration::ZERO),
            durability_mode: Some(durability_mode),
            ..OpenOptions::default()
        }
    }
}

/// The crash policy a power cut or a last-step cut is built under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Policy {
    /// Strict POSIX: only a directory sync persists a new entry.
    Strict,
    /// A file sync also persists its own new entry (ext4, APFS in practice).
    Kill,
}

impl Policy {
    const BOTH: [Policy; 2] = [Policy::Strict, Policy::Kill];

    fn policy(self) -> CrashPolicy {
        match self {
            Policy::Strict => CrashPolicy::default(),
            Policy::Kill => CrashPolicy::pessimistic(EntryDurability::FileSyncPersists),
        }
    }
}

/// One transition of a sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Commit,
    /// One transaction creating this many nodes (2 to 4).
    CommitBatch(u8),
    Checkpoint,
    Restart,
    PowerCut {
        policy: Policy,
    },
    /// A commit the process dies in after this many mutating calls.
    KillInCommit {
        after: u8,
    },
    /// A checkpoint the process dies in after this many mutating calls.
    KillInCheckpoint {
        after: u8,
    },
}

impl Step {
    /// The step as Rust source, for pasting into `REPLAYS`.
    fn literal(&self) -> String {
        match self {
            Step::Commit => "Step::Commit".into(),
            Step::CommitBatch(k) => format!("Step::CommitBatch({k})"),
            Step::Checkpoint => "Step::Checkpoint".into(),
            Step::Restart => "Step::Restart".into(),
            Step::PowerCut { policy } => format!("Step::PowerCut {{ policy: Policy::{policy:?} }}"),
            Step::KillInCommit { after } => format!("Step::KillInCommit {{ after: {after} }}"),
            Step::KillInCheckpoint { after } => {
                format!("Step::KillInCheckpoint {{ after: {after} }}")
            }
        }
    }
}

fn literal(steps: &[Step]) -> String {
    let items: Vec<String> = steps.iter().map(Step::literal).collect();
    format!("&[{}]", items.join(", "))
}

/// The rows the model expects the store to hold, as attempted.
#[derive(Default)]
struct Model {
    /// Row values in commit order: acknowledged, or observed after a reopen.
    history: Vec<i64>,
    /// The row counts that end a commit.
    bounds: Vec<usize>,
    next_seq: i64,
    /// Rows the current disk was seeded with by a power cut.
    floor_base: usize,
}

/// The mutating calls a commit and a checkpoint make, measured from a trace
/// (the smallest seen, so a kill drawn below it always fires inside the step).
/// A checkpoint publishes less when no commit is pending, so it has two.
#[derive(Clone, Copy, Debug)]
struct Budgets {
    commit: usize,
    /// A checkpoint with commits not yet published.
    dirty: usize,
    /// A checkpoint with nothing new to publish.
    clean: usize,
}

/// A measured call count as a kill's `after`.
fn budget_u8(calls: usize) -> u8 {
    u8::try_from(calls).expect("a measured call count fits a kill budget")
}

/// The `after` that kills a checkpoint right after its first rename to
/// `manifest.json` (before the directory sync), read from a measured
/// checkpoint with a commit pending: the call index depends on the snapshot
/// codec the build has.
fn first_manifest_rename_calls(mode: Mode) -> u8 {
    let mut sut = Sut::new(mode).expect("measurement store");
    sut.step(Step::Commit).expect("a commit");
    let from = sut.vfs.trace_len();
    sut.step(Step::Checkpoint).expect("a checkpoint");
    let trace = sut.vfs.trace();
    let mut calls = 0;
    for event in trace[from..].iter().filter(|e| e.is_mutating()) {
        calls += 1;
        if matches!(event, VfsEvent::Rename { to, .. } if to == codec().checkpoint_image()) {
            return budget_u8(calls);
        }
    }
    panic!("a checkpoint renames a manifest into place");
}

fn mutating(trace: &[VfsEvent]) -> usize {
    trace.iter().filter(|e| e.is_mutating()).count()
}

fn budgets(mode: Mode) -> Budgets {
    static CELLS: [OnceLock<Budgets>; 4] = [const { OnceLock::new() }; 4];
    let cell = &CELLS[Mode::ALL.iter().position(|m| *m == mode).expect("a mode")];
    *cell.get_or_init(|| {
        let mut sut = Sut::new(mode).expect("measurement store");
        let mut b = Budgets {
            commit: usize::MAX,
            dirty: usize::MAX,
            clean: usize::MAX,
        };
        let calls = |sut: &mut Sut, step| {
            let before = mutating(&sut.vfs.trace());
            sut.step(step).expect("a measured step");
            mutating(&sut.vfs.trace()) - before
        };
        b.clean = b.clean.min(calls(&mut sut, Step::Checkpoint));
        for _ in 0..2 {
            b.commit = b.commit.min(calls(&mut sut, Step::Commit));
            b.dirty = b.dirty.min(calls(&mut sut, Step::Checkpoint));
            b.clean = b.clean.min(calls(&mut sut, Step::Checkpoint));
        }
        b
    })
}

/// How many drawn kills fired inside their step.
static KILLS: [[AtomicUsize; 2]; 4] = [const { [AtomicUsize::new(0), AtomicUsize::new(0)] }; 4];

fn kills(mode: Mode) -> &'static [AtomicUsize; 2] {
    &KILLS[Mode::ALL.iter().position(|m| *m == mode).expect("a mode")]
}

/// The system under test: a `Database` on a `CrashVfs`, and the model.
struct Sut {
    mode: Mode,
    vfs: Arc<CrashVfs>,
    db: Option<Database>,
    model: Model,
    /// The trace window of the last step when it was a commit or checkpoint.
    last: Option<(usize, usize)>,
    /// The rows the last completed checkpoint published (what a checkpoint
    /// with nothing pending would not rewrite).
    published: usize,
    /// Whether the last-step enumeration also tries torn writes and
    /// directory orders (`RELATE_DB_CRASH_DEEP`).
    deep: bool,
    /// Whether the last kill step fired inside its step.
    fired: Option<bool>,
}

impl Drop for Sut {
    fn drop(&mut self) {
        if let Some(db) = self.db.take() {
            db.leak_without_checkpoint();
        }
    }
}

fn violation(vfs: &CrashVfs, at: usize, check: Check, source: Source, detail: String) -> Violation {
    Violation {
        check,
        source,
        detail,
        excerpt: oracle::excerpt(&vfs.trace(), at),
    }
}

/// Open `mode`'s store on `vfs` and read its rows.
fn open_rows(vfs: &Arc<CrashVfs>, mode: Mode) -> Result<(Database, Vec<i64>), String> {
    let db = Database::open_vfs(Arc::clone(vfs) as _, mode.options())
        .map_err(|e| format!("open failed: {e}"))?;
    let rows = match read_rows(&db) {
        Ok(rows) => rows,
        Err(e) => {
            db.leak_without_checkpoint();
            return Err(e);
        }
    };
    Ok((db, rows))
}

impl Sut {
    fn new(mode: Mode) -> Result<Self, Violation> {
        let vfs = CrashVfs::over(Arc::new(MemoryVfs::new()), mode.durable());
        let db = Database::open_vfs(Arc::clone(&vfs) as _, mode.options()).map_err(|e| {
            violation(
                &vfs,
                0,
                Check::OpenFailed,
                Source::Run,
                format!("creating open: {e}"),
            )
        })?;
        Ok(Self {
            mode,
            vfs,
            db: Some(db),
            model: Model {
                bounds: vec![0],
                ..Model::default()
            },
            last: None,
            published: 0,
            deep: std::env::var("RELATE_DB_CRASH_DEEP").is_ok_and(|v| !v.is_empty() && v != "0"),
            fired: None,
        })
    }

    fn db(&self) -> &Database {
        self.db.as_ref().expect("the handle is open")
    }

    fn fail(&self, check: Check, source: Source, detail: String) -> Violation {
        violation(&self.vfs, self.vfs.trace_len(), check, source, detail)
    }

    fn query(&self, text: &str) -> relate::Result<()> {
        self.db().connect()?.query(text).map(|_| ())
    }

    /// The statement creating the next `k` rows.
    fn commit_text(&self, k: usize) -> (String, i64) {
        let first = self.model.next_seq;
        let text = if k == 1 {
            format!("CREATE (:C {{seq: {first}}})")
        } else {
            format!(
                "UNWIND range({first}, {}) AS s CREATE (:C {{seq: s}})",
                first + k as i64 - 1
            )
        };
        (text, first)
    }

    /// Record `k` rows acknowledged.
    fn acked(&mut self, k: usize, first: i64) {
        self.model.history.extend(first..first + k as i64);
        self.model.next_seq = first + k as i64;
        self.model.bounds.push(self.model.history.len());
        self.vfs.mark(Annotation::new(
            oracle::ACK,
            &[self.model.history.len() as u64],
        ));
    }

    fn commit(&mut self, k: usize) -> Result<(), Violation> {
        let due = self.checkpoint_due();
        let (text, first) = self.commit_text(k);
        let len = self.model.history.len() as u64;
        self.vfs
            .mark(Annotation::new(oracle::BEGIN, &[len, len + k as u64]));
        let lo = self.vfs.trace_len();
        self.query(&text).map_err(|e| {
            self.fail(
                Check::StepFailed,
                Source::Run,
                format!("commit failed: {e}"),
            )
        })?;
        self.acked(k, first);
        if due {
            self.settle(lo);
        }
        self.last = Some((lo, self.vfs.trace_len()));
        Ok(())
    }

    /// A checkpoint returned `Ok`: everything acknowledged is published.
    fn checkpointed(&mut self) {
        let rows = self.model.history.len();
        self.vfs
            .mark(Annotation::new(oracle::CKPT_OK, &[rows as u64]));
        self.published = rows;
    }

    fn checkpoint(&mut self) -> Result<(), Violation> {
        let lo = self.vfs.trace_len();
        self.db().checkpoint().map_err(|e| {
            self.fail(
                Check::StepFailed,
                Source::Run,
                format!("checkpoint failed: {e}"),
            )
        })?;
        self.checkpointed();
        self.last = Some((lo, self.vfs.trace_len()));
        Ok(())
    }

    /// Judge reopened `rows` against `attempted` (the history, plus an
    /// in-doubt tail) and adopt them as the history.
    fn adopt(
        &mut self,
        rows: Vec<i64>,
        extra: Option<i64>,
        floor: usize,
        ceiling: usize,
        source: Source,
        at: usize,
    ) -> Result<(), Violation> {
        let mut attempted = self.model.history.clone();
        let mut bounds = self.model.bounds.clone();
        if let Some(seq) = extra {
            attempted.push(seq);
            bounds.push(attempted.len());
        }
        let expect = Expect {
            attempted: &attempted,
            bounds: &bounds,
            floor,
            ceiling,
        };
        if let Err((check, detail)) = oracle::judge(&rows, &expect) {
            return Err(violation(&self.vfs, at, check, source, detail));
        }
        bounds.retain(|b| *b <= rows.len());
        self.model.history = rows;
        self.model.bounds = bounds;
        Ok(())
    }

    /// Drop the handle as a dead process leaves it, then reopen on the same
    /// disk and judge what recovery found.
    fn reopen(
        &mut self,
        extra: Option<i64>,
        ceiling: usize,
        source: Source,
    ) -> Result<(), Violation> {
        if let Some(db) = self.db.take() {
            db.leak_without_checkpoint();
        }
        self.vfs.revive();
        let at = self.vfs.trace_len();
        let (db, rows) =
            open_rows(&self.vfs, self.mode).map_err(|e| self.fail(Check::OpenFailed, source, e))?;
        self.db = Some(db);
        let floor = self.model.history.len();
        self.adopt(rows, extra, floor, ceiling, source, at)?;
        self.published = self.published.min(self.model.history.len());
        Ok(())
    }

    fn kill_commit(&mut self, after: u8) -> Result<(), Violation> {
        let (text, first) = self.commit_text(1);
        let len = self.model.history.len();
        self.vfs.mark(Annotation::new(
            oracle::BEGIN,
            &[len as u64, len as u64 + 1],
        ));
        let due = self.checkpoint_due();
        let lo = self.vfs.trace_len();
        self.vfs.arm_crash_after(usize::from(after));
        let outcome = self.query(&text);
        let dead = self.vfs.state() == CrashState::Dead;
        self.fired = Some(dead);
        match outcome {
            Ok(()) => {
                self.vfs.revive();
                self.acked(1, first);
                if due {
                    self.settle(lo);
                }
                Ok(())
            }
            Err(_) if dead => {
                self.model.next_seq += 1;
                self.reopen(Some(first), len + 1, Source::Kill)
            }
            Err(e) => Err(self.fail(
                Check::StepFailed,
                Source::Run,
                format!("commit failed: {e}"),
            )),
        }
    }

    /// `after` is exact: the kill lands after that many mutating calls of
    /// this checkpoint, which makes `calls` of them (measured per mode, fewer
    /// when nothing is pending). An `after` past that is a refusal, never
    /// a silently reduced kill point.
    fn kill_checkpoint(&mut self, after: u8) -> Result<(), Violation> {
        let b = budgets(self.mode);
        let calls = if self.model.history.len() > self.published {
            b.dirty
        } else {
            b.clean
        };
        assert!(
            calls > 0,
            "the measured checkpoint cost for {:?} is 0 calls, so a kill cannot fire inside it",
            self.mode
        );
        assert!(
            usize::from(after) < calls,
            "KillInCheckpoint {{ after: {after} }} is past the {calls} calls this {:?} checkpoint \
             makes: the declared kill point cannot be the executed one",
            self.mode
        );
        self.vfs.arm_crash_after(usize::from(after));
        let outcome = self.db().checkpoint();
        let dead = self.vfs.state() == CrashState::Dead;
        self.fired = Some(dead);
        assert!(
            dead,
            "KillInCheckpoint {{ after: {after} }} did not fire inside the {calls}-call checkpoint"
        );
        match outcome {
            Ok(()) => {
                self.vfs.revive();
                self.checkpointed();
                Ok(())
            }
            Err(_) if dead => self.reopen(None, self.model.history.len(), Source::Kill),
            Err(e) => Err(self.fail(
                Check::StepFailed,
                Source::Run,
                format!("checkpoint failed: {e}"),
            )),
        }
    }

    fn power_cut(&mut self, policy: Policy) -> Result<(), Violation> {
        let trace = self.vfs.trace();
        let at = trace.len();
        if let Some(db) = self.db.take() {
            db.leak_without_checkpoint();
        }
        let floor = oracle::cut_floor(self.mode, &trace, at, self.model.floor_base);
        // A memory disk dies with its process: nothing is left to open.
        let img = match self.mode {
            Mode::Memory => CrashImage::new([]),
            _ => crash_image(&trace, at, &Persistence::PowerLoss, &policy.policy())
                .expect("a recorded trace builds an image"),
        };
        let vfs = CrashVfs::over_image(&img, self.mode.durable()).expect("the image seeds a disk");
        let (db, rows) = match open_rows(&vfs, self.mode) {
            Ok(opened) => opened,
            Err(e) => {
                return Err(Violation {
                    check: Check::OpenFailed,
                    source: Source::Cut,
                    detail: e,
                    excerpt: oracle::excerpt(&trace, at),
                })
            }
        };
        let ceiling = self.model.history.len();
        let judged = self.adopt_in(&trace, rows.clone(), floor, ceiling, Source::Cut, at);
        judged?;
        self.model.floor_base = rows.len();
        self.published = oracle::checkpointed_seq(&trace, at).min(rows.len());
        self.vfs = vfs;
        self.db = Some(db);
        self.last = None;
        Ok(())
    }

    /// [`Sut::adopt`] against a trace that is not the live disk's.
    fn adopt_in(
        &mut self,
        trace: &[VfsEvent],
        rows: Vec<i64>,
        floor: usize,
        ceiling: usize,
        source: Source,
        at: usize,
    ) -> Result<(), Violation> {
        let attempted = self.model.history.clone();
        let expect = Expect {
            attempted: &attempted,
            bounds: &self.model.bounds,
            floor,
            ceiling,
        };
        if let Err((check, detail)) = oracle::judge(&rows, &expect) {
            return Err(Violation {
                check,
                source,
                detail,
                excerpt: oracle::excerpt(trace, at),
            });
        }
        self.model.bounds.retain(|b| *b <= rows.len());
        self.model.history = rows;
        Ok(())
    }

    fn step(&mut self, step: Step) -> Result<(), Violation> {
        self.fired = None;
        if !matches!(step, Step::Commit | Step::CommitBatch(_) | Step::Checkpoint) {
            self.last = None;
        }
        match step {
            Step::Commit => self.commit(1),
            Step::CommitBatch(k) => self.commit(usize::from(k)),
            Step::Checkpoint => self.checkpoint(),
            Step::Restart => {
                let len = self.model.history.len();
                self.reopen(None, len, Source::Restart)
            }
            Step::PowerCut { policy } => self.power_cut(policy),
            Step::KillInCommit { after } => self.kill_commit(after),
            Step::KillInCheckpoint { after } => self.kill_checkpoint(after),
        }
    }

    /// The end-of-run checks: the `Full` ack audit, then every crash point
    /// inside the last commit or checkpoint under both policies.
    fn finish(&mut self) -> Result<(), Violation> {
        let trace = self.vfs.trace();
        let audited = match self.mode {
            Mode::Full => oracle::audit_acks(&trace),
            // The relaxed modes acknowledge before a barrier by design; a
            // memory disk has none to audit.
            Mode::EverySecond | Mode::Snapshot | Mode::Memory => Ok(()),
        };
        audited.map_err(|detail| {
            violation(
                &self.vfs,
                trace.len(),
                Check::AckBeforeBarrier,
                Source::Run,
                detail,
            )
        })?;
        let Some((lo, hi)) = self.last.filter(|_| self.mode.durable()) else {
            return Ok(());
        };
        let deep = self.deep;
        let mut seen = HashSet::new();
        for at in crash_points(&trace).filter(|at| *at > lo && *at <= hi) {
            for policy in Policy::BOTH {
                let choices = if deep {
                    persistence_choices(&trace, at, &PersistenceBound::default(), &policy.policy())
                        .expect("choices of a recorded trace")
                } else {
                    vec![Persistence::PowerLoss]
                };
                for choice in choices {
                    self.cut_at(&trace, at, policy, &choice, &mut seen)?;
                }
            }
        }
        Ok(())
    }

    fn cut_at(
        &self,
        trace: &[VfsEvent],
        at: usize,
        policy: Policy,
        choice: &Persistence,
        seen: &mut HashSet<u64>,
    ) -> Result<(), Violation> {
        let floor = oracle::cut_floor(self.mode, trace, at, self.model.floor_base);
        let ceiling = self.model.history.len();
        let img = crash_image(trace, at, choice, &policy.policy())
            .expect("a recorded trace builds an image");
        if !seen.insert(fingerprint(&img, (floor, ceiling))) {
            return Ok(());
        }
        let found = |check, detail| Violation {
            check,
            source: Source::LastStep,
            detail: format!("{choice:?} under {policy:?}: {detail}"),
            excerpt: oracle::excerpt(trace, at),
        };
        let vfs = CrashVfs::over_image(&img, self.mode.durable()).expect("the image seeds a disk");
        let (db, rows) = open_rows(&vfs, self.mode).map_err(|e| found(Check::OpenFailed, e))?;
        db.leak_without_checkpoint();
        let expect = Expect {
            attempted: &self.model.history,
            bounds: &self.model.bounds,
            floor,
            ceiling,
        };
        oracle::judge(&rows, &expect).map_err(|(check, detail)| found(check, detail))
    }
}

/// Run `steps` on a fresh store in `mode`.
fn run(mode: Mode, steps: &[Step]) -> Result<(), Violation> {
    run_at(mode, steps, None)
}

/// [`run`], with the deep enumeration forced on (`Some(true)`) or left to
/// the environment (`None`).
fn run_at(mode: Mode, steps: &[Step], deep: Option<bool>) -> Result<(), Violation> {
    let mut sut = Sut::new(mode)?;
    sut.deep = deep.unwrap_or(sut.deep);
    for step in steps {
        sut.step(*step)?;
        if let (Step::KillInCommit { .. } | Step::KillInCheckpoint { .. }, Some(fired)) =
            (step, sut.fired)
        {
            kills(mode)[0].fetch_add(1, Ordering::Relaxed);
            kills(mode)[1].fetch_add(usize::from(fired), Ordering::Relaxed);
        }
    }
    sut.finish()
}

/// [`run`], with a finding a listed defect explains passing.
fn verdict(mode: Mode, steps: &[Step]) -> Result<(), String> {
    match run(mode, steps) {
        Ok(()) => Ok(()),
        Err(v)
            if DB_EXPECTED_FAILURES
                .iter()
                .any(|e| e.explains(mode, steps, &v)) =>
        {
            Ok(())
        }
        Err(v) => Err(format!(
            "{:?} ({:?}) in {mode:?}: {}\n{}",
            v.check, v.source, v.detail, v.excerpt
        )),
    }
}

/// Compile-time guard: a new `Step` variant must be named here, which is
/// where `step_strategy` below must also draw it.
fn _every_step_is_drawn(step: Step) {
    match step {
        Step::Commit
        | Step::CommitBatch(_)
        | Step::Checkpoint
        | Step::Restart
        | Step::PowerCut { .. }
        | Step::KillInCommit { .. }
        | Step::KillInCheckpoint { .. } => {}
    }
}

fn step_strategy(mode: Mode) -> impl Strategy<Value = Step> {
    let b = budgets(mode);
    prop_oneof![
        6 => Just(Step::Commit),
        1 => (2u8..=4).prop_map(Step::CommitBatch),
        2 => Just(Step::Checkpoint),
        1 => Just(Step::Restart),
        1 => prop::sample::select(&Policy::BOTH[..]).prop_map(|policy| Step::PowerCut { policy }),
        1 => (0..budget_u8(b.commit)).prop_map(|after| Step::KillInCommit { after }),
        // In range for a checkpoint with or without a commit pending.
        1 => (0..budget_u8(b.dirty.min(b.clean))).prop_map(|after| Step::KillInCheckpoint { after }),
    ]
}

fn config() -> Config {
    let mut config = Config {
        failure_persistence: None,
        ..Config::default()
    };
    if std::env::var_os("PROPTEST_CASES").is_none() {
        config.cases = 32;
    }
    if matches!(config.rng_seed, RngSeed::Random) {
        config.rng_seed = RngSeed::Fixed(PINNED_SEED);
    }
    config
}

fn sampled(mode: Mode) {
    let config = config();
    let seed = config.rng_seed;
    let mut runner = TestRunner::new(config);
    let strategy = prop::collection::vec(step_strategy(mode), 1..=12);
    let outcome = runner.run(&strategy, |steps| {
        verdict(mode, &steps).map_err(TestCaseError::fail)
    });
    let (drawn, fired) = (
        kills(mode)[0].load(Ordering::Relaxed),
        kills(mode)[1].load(Ordering::Relaxed),
    );
    eprintln!("{mode:?}: {fired} of {drawn} drawn kills fired inside their step");
    if let Err(error) = outcome {
        let (reason, steps) = match error {
            TestError::Fail(reason, steps) => (reason.to_string(), steps),
            TestError::Abort(reason) => panic!("proptest aborted: {reason}"),
        };
        panic!(
            "durability crash model violated\nmode: {mode:?}\nseed: {seed:?}\nreplay: (Mode::{mode:?}, {})\n{reason}",
            literal(&steps)
        );
    }
}

#[test]
fn full_sampled_sequences_hold() {
    sampled(Mode::Full);
}

#[test]
fn everysecond_sampled_sequences_hold() {
    sampled(Mode::EverySecond);
}

#[test]
fn snapshot_sampled_sequences_hold() {
    sampled(Mode::Snapshot);
}

#[test]
fn memory_sampled_sequences_hold() {
    sampled(Mode::Memory);
}

/// Sequences a past failure shrank to, pasted from a failure report. Each
/// must stay green once its defect is fixed.
const REPLAYS: &[(Mode, &[Step])] = &[];

#[test]
fn replay_regressions() {
    for (mode, steps) in REPLAYS {
        verdict(*mode, steps).unwrap_or_else(|e| panic!("{mode:?} {}: {e}", literal(steps)));
    }
}

/// A drawn kill is spent inside its step. Every commit budget below the
/// measured call count fires and the count itself does not (except in
/// `EverySecond`, whose timer's barrier can spend budget early); a checkpoint
/// kill fires for every `after`, with a commit pending and without.
#[test]
fn kill_budgets_are_spent_inside_their_step() {
    for mode in Mode::ALL {
        let b = budgets(mode);
        for after in 0..=budget_u8(b.commit) {
            let mut sut = Sut::new(mode).expect("store");
            sut.step(Step::Commit).expect("a commit");
            sut.step(Step::KillInCommit { after })
                .expect("the kill step");
            let fired = sut.fired.expect("a kill step reports");
            if usize::from(after) < b.commit {
                assert!(fired, "{mode:?} commit kill after {after} did not fire");
            } else if mode.kill_budget_is_exact() {
                assert!(
                    !fired,
                    "{mode:?} commit kill after {after} outlived the commit"
                );
            }
        }
        for (pending, calls) in [(false, b.clean), (true, b.dirty)] {
            for after in 0..budget_u8(calls) {
                let mut sut = Sut::new(mode).expect("store");
                if pending {
                    sut.step(Step::Commit).expect("a commit");
                }
                sut.step(Step::KillInCheckpoint { after })
                    .expect("the kill step");
                assert_eq!(
                    sut.fired,
                    Some(true),
                    "{mode:?} kill after {after} ({pending})"
                );
            }
        }
    }
}

/// A kill declared past the checkpoint's cost fails loudly.
#[test]
#[should_panic(expected = "is past the")]
fn a_checkpoint_kill_past_its_budget_is_refused() {
    let mut sut = Sut::new(Mode::Full).expect("store");
    let after = budget_u8(budgets(Mode::Full).clean);
    let _ = sut.step(Step::KillInCheckpoint { after });
}

/// The `:memory:` store: commits and a checkpoint are visible (no crash model
/// applies; nothing is durable).
#[test]
fn memory_uri_smoke() {
    let db = Database::open_with(":memory:", Mode::Full.options()).expect("open :memory:");
    let mut conn = db.connect().expect("connect");
    conn.query("CREATE (:C {seq: 1})").expect("commit");
    conn.query("UNWIND [2, 3] AS s CREATE (:C {seq: s})")
        .expect("batch");
    db.checkpoint().expect("checkpoint");
    drop(conn);
    assert_eq!(read_rows(&db).expect("rows"), vec![1, 2, 3]);
}

/// `EverySecond`'s timer barriers an acknowledged commit: wait (at most 3 s)
/// for a WAL barrier in the trace, cut the power, and the commit survives.
/// Outside the proptest because it reads the clock; it is the only check that
/// fails when the timer never barriers, which the floor cannot (see the
/// module doc).
#[test]
fn everysecond_timer_barriers_an_acked_commit() {
    let mut sut = Sut::new(Mode::EverySecond).expect("store");
    sut.step(Step::Commit).expect("a commit");
    let started = Instant::now();
    let barriered = |vfs: &CrashVfs| {
        vfs.trace()
            .iter()
            .any(|e| matches!(e, VfsEvent::Barrier { path } if path.starts_with(&wal_prefix())))
    };
    while !barriered(&sut.vfs) && started.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        barriered(&sut.vfs),
        "no WAL barrier within 3 s of an acknowledged commit"
    );
    sut.step(Step::PowerCut {
        policy: Policy::Strict,
    })
    .expect("the commit survives a cut");
    assert_eq!(sut.model.history, vec![0]);
}
