//! The bounded-exhaustive driver: every sequence of at most `N` steps over the
//! alphabet, every mutating VFS call of the last step as a crash point, every
//! persistence choice inside the stated bound, under both values of the
//! trusted-base policy knob.

use std::sync::Arc;

use relate_storage::{NativeVfs, SnapshotCodecKind};
use relate_test_support::crash_vfs::{
    crash_points, out_of_order_choices, persistence_choices, CrashPolicy, EntryDurability,
    Persistence, PersistenceBound, VfsEvent,
};

use crate::oracle::{
    check_image, recycle_after_publication, Ctx, Depth, Disk, Finding, Seen, Stops,
};
use crate::sut::{Run, Step, ALPHABET, KILL_POLICY};

/// What a red crash-model run tells whoever hit it (ADR-0966): recovery must
/// restore the durable prefix after any power cut (INV-DUR-1..3), and every
/// finding is a durability defect of the WAL or checkpoint code.
pub const FIX: &str = "\nWhy it is a rule: ADR-0966: recovery must restore the durable prefix after any power cut (INV-DUR-1..3); no confirmed defect is open, so every finding is a new one.\nHow to fix: fix the WAL or checkpoint code so recovery holds, and keep the minimal trace as a regression test.\nEscalate when: a finding cannot be fixed in the change that exposed it: file it with the trace and ask the human driver before listing it.\nAll gates: docs/testing/verification-gates.md";

/// The environment knob naming the sequence-length bound.
pub const DEPTH_ENV: &str = "RELATE_CRASH_DEPTH";

/// The length bound `N` of the pull-request lane.
pub const DEFAULT_DEPTH: usize = 4;

/// `N` from [`DEPTH_ENV`], else [`DEFAULT_DEPTH`].
pub fn crash_depth() -> usize {
    match std::env::var(DEPTH_ENV) {
        Ok(value) => value
            .parse()
            .unwrap_or_else(|_| panic!("{DEPTH_ENV} must be a number, got {value:?}")),
        Err(std::env::VarError::NotPresent) => DEFAULT_DEPTH,
        Err(std::env::VarError::NotUnicode(value)) => {
            panic!("{DEPTH_ENV} must be a number, got non-UTF-8 {value:?}")
        }
    }
}

/// Both values of the one trusted-base knob.
pub const POLICIES: [CrashPolicy; 2] = [
    KILL_POLICY,
    CrashPolicy::pessimistic(EntryDurability::DirSyncOnly),
];

/// The codecs the exhaustive enumeration covers (JSON always; Parquet when
/// compiled). The markdown vault is left to the sampled tier: its checkpoint
/// publication is many files and a journal, which multiplies the crash points
/// per step and would several-fold the sweep's wall clock.
pub fn codecs() -> Vec<SnapshotCodecKind> {
    [SnapshotCodecKind::Parquet, SnapshotCodecKind::Json]
        .into_iter()
        .filter(|codec| codec.is_compiled())
        .collect()
}

/// The codecs the sampled tier covers: [`codecs`] and the markdown vault.
pub fn sampled_codecs() -> Vec<SnapshotCodecKind> {
    let mut all = codecs();
    all.push(SnapshotCodecKind::Markdown);
    all
}

/// Every sequence of exactly `len` steps over `alphabet`.
pub fn sequences(alphabet: &[Step], len: usize) -> Vec<Vec<Step>> {
    let mut all = vec![Vec::new()];
    for _ in 0..len {
        all = all
            .into_iter()
            .flat_map(|seq| {
                alphabet.iter().map(move |step| {
                    let mut next = seq.clone();
                    next.push(*step);
                    next
                })
            })
            .collect();
    }
    all
}

/// A finding with the sequence that produced it.
#[derive(Clone, Debug)]
pub struct Located {
    pub steps: Vec<Step>,
    pub finding: Finding,
}

impl Located {
    /// The one report form of a finding: its invariant names, the steps it
    /// ran on, its detail and the remediation block (ADR-0966).
    pub fn report(&self) -> String {
        let invariants: Vec<String> = self
            .finding
            .kinds
            .iter()
            .map(|k| k.invariant().to_string())
            .collect();
        format!(
            "{invariants:?}: finding on {:?}: {} ({:?})\n{self:?}{FIX}",
            self.steps, self.finding.detail, self.finding.persistence
        )
    }
}

/// The crash points and removal events the last step of a sequence wrote in
/// `run`'s recorded trace. A power cut starts a new epoch on a seeded trace:
/// its cut image was a crash point of the shorter sequence, and the open
/// that follows is INV-DUR-2's, so its range is empty.
#[derive(Clone)]
pub struct TraceWindow {
    /// Crash-point positions the last step wrote: the creating open's whole
    /// trace, position 0 included, before any step ran.
    points: std::ops::Range<usize>,
    epoch: u64,
}

impl TraceWindow {
    /// The window before any step ran: the creating open's crash points,
    /// position 0 included (for the empty sequence the open is the last
    /// step).
    pub fn new(run: &Run) -> Self {
        let len = run.vfs.trace().len();
        Self {
            points: 0..len + 1,
            epoch: run.epoch(),
        }
    }

    /// Advance across a step that ran to completion (or stopped at a kill,
    /// after which the process restarted on the same trace): a step in a new
    /// epoch starts an empty range.
    pub fn advance(&mut self, run: &Run) {
        let len = run.vfs.trace().len();
        let epoch = run.epoch();
        let start = if epoch != self.epoch {
            len
        } else {
            self.points.end - 1
        };
        *self = Self {
            points: (start + 1)..(len + 1),
            epoch,
        };
    }

    /// This window widened back to crash point `at`, when the step wrote
    /// nothing after it (a restart that wrote nothing leaves the epoch's last
    /// crash point to an earlier step).
    pub fn reaching(&self, at: usize) -> Self {
        Self {
            points: self.points.start.min(at)..self.points.end,
            epoch: self.epoch,
        }
    }

    /// The crash-point positions the last step wrote.
    pub fn points(&self) -> std::ops::Range<usize> {
        self.points.clone()
    }

    /// The trace event indices the last step wrote: each crash-point
    /// position names the event that preceded it.
    pub fn removals(&self) -> std::ops::Range<usize> {
        self.points.start.saturating_sub(1)..self.points.end.saturating_sub(1)
    }
}

/// Run `steps` and check every crash point of its last step (of the initial
/// open, for the empty sequence).
pub fn explore(steps: &[Step], scope: &Scope<'_>, seen: &mut Seen) -> Vec<Located> {
    let Scope { sweep, codec } = *scope;
    let mut run = match sweep.disk {
        Disk::Memory => Run::on_memory(codec),
        Disk::Native(root) => {
            // The run directory must outlive the `NativeVfs` built over it;
            // it lives under the caller's root, which removes it.
            let dir = tempfile::tempdir_in(root).expect("run dir").keep();
            Run::start(Arc::new(NativeVfs::new(&dir)), codec)
        }
    };
    let mut window = TraceWindow::new(&run);
    for step in steps {
        run.apply(*step);
        window.advance(&run);
    }
    if let Some(stop) = run.stopped() {
        seen.stopped(stop);
        return Vec::new();
    }
    check_last_step(&run, steps, &window, scope, seen)
}

/// The knobs one sweep runs under: the disk, the persistence bound and how
/// deeply each image is checked. A [`Scope`] adds the job's codec.
#[derive(Clone, Copy)]
pub struct Sweep<'a> {
    pub disk: Disk<'a>,
    pub bound: &'a PersistenceBound,
    pub depth: Depth,
}

/// What a check runs under: a sweep's knobs and the job's codec.
#[derive(Clone, Copy)]
pub struct Scope<'a> {
    pub sweep: Sweep<'a>,
    pub codec: SnapshotCodecKind,
}

/// Every persistence choice a crash point enumerates under `bound`:
/// `persistence_choices`, plus `out_of_order_choices` whenever the bound
/// enables zero-filled unsynced writes (ADR-1025 §5, ADR-1028).
fn all_persistence_choices(
    trace: &[VfsEvent],
    at: usize,
    bound: &PersistenceBound,
    policy: &CrashPolicy,
) -> Vec<Persistence> {
    let mut choices = persistence_choices(trace, at, bound, policy).expect("choices");
    if bound.zero_fill {
        choices.extend(out_of_order_choices(trace, at, policy).expect("out-of-order choices"));
    }
    choices
}

/// Check every crash point of the step that ran in the trace `window` of
/// `run`, against the run's model: the one check both the exhaustive driver
/// and the sampled tier make.
pub fn check_last_step(
    run: &Run,
    steps: &[Step],
    window: &TraceWindow,
    scope: &Scope<'_>,
    seen: &mut Seen,
) -> Vec<Located> {
    let Scope { sweep, codec } = *scope;
    let Sweep { disk, bound, depth } = sweep;
    let trace = run.vfs.trace();
    let ctx = Ctx {
        model: &run.model,
        trace: &trace,
        codec,
        depth,
        disk,
    };
    let mut out = Vec::new();
    let points: Vec<usize> = crash_points(&trace)
        .filter(|at| window.points().contains(at))
        .collect();
    for policy in POLICIES {
        if let Err(finding) =
            recycle_after_publication(&run.model, &trace, window.removals(), &policy)
        {
            out.push(Located {
                steps: steps.to_vec(),
                finding: *finding,
            });
        }
        for &at in &points {
            for p in all_persistence_choices(&trace, at, bound, &policy) {
                if let Err(finding) = check_image(&ctx, at, &p, &policy, seen) {
                    out.push(Located {
                        steps: steps.to_vec(),
                        finding: *finding,
                    });
                }
            }
        }
    }
    out
}

/// Explore every sequence of length `0..=n` of the one-epoch alphabet on
/// `sweep.disk`, spread over the available cores. Every finding comes back,
/// sorted by sequence length.
pub fn explore_all(n: usize, sweep: Sweep<'_>) -> Vec<Located> {
    explore_all_counted(ALPHABET, n, sweep).0
}

/// [`explore_all`] over `alphabet`, with the sequences that stopped where
/// the model cannot judge them, by reason.
pub fn explore_all_counted(alphabet: &[Step], n: usize, sweep: Sweep<'_>) -> (Vec<Located>, Stops) {
    explore_codecs(&codecs(), alphabet, n, sweep)
}

/// [`explore_all_counted`] over `codecs`: each job runs its own codec.
pub fn explore_codecs(
    codecs: &[SnapshotCodecKind],
    alphabet: &[Step],
    n: usize,
    sweep: Sweep<'_>,
) -> (Vec<Located>, Stops) {
    let jobs: Vec<(Vec<Step>, SnapshotCodecKind)> = (0..=n)
        .flat_map(|len| sequences(alphabet, len))
        .flat_map(|seq| codecs.iter().map(move |codec| (seq.clone(), *codec)))
        .collect();
    let (mut found, stops) = explore_jobs(&jobs, sweep);
    found.sort_by_key(|l| l.steps.len());
    (found, stops)
}

/// Run every (sequence, codec) job on the available cores and merge their
/// findings and stop histograms.
fn explore_jobs(
    jobs: &[(Vec<Step>, SnapshotCodecKind)],
    sweep: Sweep<'_>,
) -> (Vec<Located>, Stops) {
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get());
    let chunk = jobs.len().div_ceil(workers).max(1);
    let mut stops = Stops::new();
    let mut found: Vec<Located> = std::thread::scope(|threads| {
        let handles: Vec<_> = jobs
            .chunks(chunk)
            .map(|part| {
                std::thread::Builder::new()
                    .stack_size(relate_test_support::BIG_STACK_BYTES)
                    .spawn_scoped(threads, move || {
                        let mut seen = Seen::default();
                        let mut findings = Vec::new();
                        for (seq, codec) in part {
                            let scope = Scope {
                                sweep,
                                codec: *codec,
                            };
                            findings.extend(explore(seq, &scope, &mut seen));
                        }
                        (findings, seen.stops().clone())
                    })
                    .expect("spawn")
            })
            .collect();
        let mut all = Vec::new();
        for handle in handles {
            let (part, stopped) = handle.join().expect("worker");
            all.extend(part);
            for (stop, count) in stopped {
                *stops.entry(stop).or_default() += count;
            }
        }
        all
    });
    found.shrink_to_fit();
    (found, stops)
}

/// Assert the INV-DUR contract over `found`, the findings of every sequence
/// checked: no crash image violates it. A finding is a durability defect of
/// the WAL or checkpoint code; fix the code and keep the minimal trace as a
/// regression test.
pub fn assert_no_findings(found: &[Located]) {
    if let Some(first) = found.first() {
        panic!(
            "{} unexplained findings; first: {}",
            found.len(),
            first.report()
        );
    }
}

/// Assert every sequence in `witnesses` recovers cleanly on `codec` under
/// `sweep`.
pub fn assert_witnesses_clean(witnesses: &[&[Step]], codec: SnapshotCodecKind, sweep: Sweep<'_>) {
    let scope = Scope { sweep, codec };
    for steps in witnesses {
        assert_no_findings(&explore(steps, &scope, &mut Seen::default()));
    }
}

/// Run the sweep over every sequence up to `n` steps of `alphabet`, report
/// its findings and duration, assert none, and return the stop histogram.
pub fn sweep_counted(alphabet: &[Step], label: &str, n: usize, sweep: Sweep<'_>) -> Stops {
    let started = std::time::Instant::now();
    let (found, stops) = explore_all_counted(alphabet, n, sweep);
    eprintln!(
        "{label} N={n}: {} findings, stopped sequences {stops:?}, {:?}",
        found.len(),
        started.elapsed()
    );
    assert!(
        stops.keys().all(|stop| stop.is_allowed()),
        "{label}: sequences stopped where the model cannot judge them: {stops:?}"
    );
    assert_no_findings(&found);
    stops
}

/// [`sweep_counted`] over the one-epoch alphabet.
pub fn sweep(label: &str, n: usize, sweep: Sweep<'_>) {
    let _ = sweep_counted(ALPHABET, label, n, sweep);
}
