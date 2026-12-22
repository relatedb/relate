//! The work oracle: a statement's front-end work (parse, lower, bind, plan,
//! no execution) is bounded by an allocation count linear in its text.
//!
//! Allocation count, not wall-clock (runner speed) and not plan size (an
//! exponential walk can leave a linear plan): at one query thread the count
//! of one `EXPLAIN` is exact and repeatable.

use relate_test_support::counting_alloc::{allocs, reset_counts};
use std::panic::{catch_unwind, AssertUnwindSafe};

/// A linear budget: `per_byte` for every byte of statement text plus a
/// `fixed` part any statement may spend whatever its length.
#[derive(Clone, Copy)]
pub struct Budget {
    pub per_byte: u64,
    pub fixed: u64,
}

impl Budget {
    /// The most a statement of `len` bytes may spend.
    pub const fn of(self, len: usize) -> u64 {
        self.per_byte * len as u64 + self.fixed
    }
}

/// Allocations the front end may spend. Measured inputs sit at 14 per byte
/// at the 99.9th percentile; pathological ones at 1,100 to 167,000.
pub const ALLOCS: Budget = Budget {
    per_byte: 200,
    fixed: 50_000,
};

/// Walk visits (the shared IR walkers' node count, `fuzz-counters` builds
/// only) the front end may spend.
pub const WALK: Budget = Budget {
    per_byte: 40,
    fixed: 2_000,
};

/// The two budgets a verdict is judged under. [`Limits::DEFAULT`] is the
/// oracle; a test may pass lower ones to drive a real finding through the
/// tooling (the minimiser) without a global switch.
#[derive(Clone, Copy)]
pub struct Limits {
    pub allocs: Budget,
    pub walk: Budget,
}

impl Limits {
    /// The oracle's own budgets.
    pub const DEFAULT: Limits = Limits {
        allocs: ALLOCS,
        walk: WALK,
    };
}

/// The most allocations a statement of `len` bytes may spend.
pub fn bound(len: usize) -> u64 {
    ALLOCS.of(len)
}

/// The most walk visits a statement of `len` bytes may spend.
pub fn walk_bound(len: usize) -> u64 {
    WALK.of(len)
}

/// What the engine answered, not whether it was within bound.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Outcome {
    /// A plan came back.
    Planned,
    /// A typed query rejection came back (syntax, semantic, type, cap): fine.
    Rejected,
    /// The engine answered with an internal, storage or I/O failure: a
    /// statement the generator makes must never reach one.
    Failed,
    /// The engine panicked.
    Panicked,
}

impl Outcome {
    fn tag(self) -> u8 {
        match self {
            Outcome::Planned => 1,
            Outcome::Rejected => 2,
            Outcome::Panicked => 3,
            Outcome::Failed => 4,
        }
    }
}

/// The shared walkers' visit count for one measurement.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WalkCount {
    /// Visits counted (`fuzz-counters` builds).
    Visits(u64),
    /// The build carries no counter: there is nothing to judge, which is
    /// not the same as zero visits.
    Uncounted,
}

impl WalkCount {
    /// Whether the walk visited more than `limit` nodes. An uncounted build
    /// has nothing to judge, so it never exceeds a walk budget.
    fn exceeds(self, limit: u64) -> bool {
        match self {
            WalkCount::Visits(visits) => visits > limit,
            WalkCount::Uncounted => false,
        }
    }

    /// The visit count of a build that carries the walk counter.
    #[cfg(feature = "fuzz-counters")]
    pub fn visits(self) -> u64 {
        match self {
            WalkCount::Visits(visits) => visits,
            WalkCount::Uncounted => unreachable!("built with fuzz-counters"),
        }
    }
}

impl std::fmt::Display for WalkCount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WalkCount::Visits(n) => write!(f, "{n}"),
            WalkCount::Uncounted => f.write_str("uncounted"),
        }
    }
}

/// What one `EXPLAIN` spent: the quantities a [`Budget`] is judged against,
/// apart from the statement's length and what the engine answered.
#[derive(Clone, Copy, Debug)]
struct Counts {
    allocs: u64,
    walk: WalkCount,
}

#[cfg(feature = "fuzz-counters")]
use relate_ir::reset_visits;
#[cfg(not(feature = "fuzz-counters"))]
fn reset_visits() {}
#[cfg(feature = "fuzz-counters")]
fn walk_count() -> WalkCount {
    WalkCount::Visits(relate_ir::visits())
}
#[cfg(not(feature = "fuzz-counters"))]
fn walk_count() -> WalkCount {
    WalkCount::Uncounted
}

/// One measured `EXPLAIN`.
#[derive(Clone, Copy, Debug)]
pub struct Measurement {
    pub len: usize,
    pub allocs: u64,
    /// Walk visits; [`WalkCount::Uncounted`] without the `fuzz-counters`
    /// feature.
    pub walk: WalkCount,
    pub outcome: Outcome,
}

/// The oracle's judgement of one measurement.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Verdict {
    Within,
    OverBound,
    /// The shared walkers visited more nodes than the text length allows:
    /// work repeated without allocating (`fuzz-counters` builds only).
    OverWalk,
    Panicked,
    Failed,
}

impl Verdict {
    /// A byte standing for the verdict, folded into the run digest.
    fn tag(self) -> u8 {
        match self {
            Verdict::Within => 0,
            Verdict::OverBound => 1,
            Verdict::Panicked => 2,
            Verdict::Failed => 3,
            Verdict::OverWalk => 4,
        }
    }

    /// Whether this verdict is a finding.
    pub fn is_finding(self) -> bool {
        self != Verdict::Within
    }
}

/// Judge what a statement of `len` bytes spent: the whole oracle, apart from
/// the measuring.
fn judge(len: usize, counts: Counts, outcome: Outcome) -> Verdict {
    judge_under(&Limits::DEFAULT, len, counts, outcome)
}

/// [`judge`] under `limits`.
fn judge_under(limits: &Limits, len: usize, counts: Counts, outcome: Outcome) -> Verdict {
    match outcome {
        Outcome::Panicked => Verdict::Panicked,
        Outcome::Failed => Verdict::Failed,
        Outcome::Planned | Outcome::Rejected if counts.allocs > limits.allocs.of(len) => {
            Verdict::OverBound
        }
        Outcome::Planned | Outcome::Rejected if counts.walk.exceeds(limits.walk.of(len)) => {
            Verdict::OverWalk
        }
        Outcome::Planned | Outcome::Rejected => Verdict::Within,
    }
}

impl Measurement {
    pub fn verdict(&self) -> Verdict {
        self.verdict_under(&Limits::DEFAULT)
    }

    /// The verdict under `limits`.
    pub fn verdict_under(&self, limits: &Limits) -> Verdict {
        judge_under(limits, self.len, self.counts(), self.outcome)
    }

    /// What the measured call spent.
    fn counts(&self) -> Counts {
        Counts {
            allocs: self.allocs,
            walk: self.walk,
        }
    }

    /// The outcome tag and verdict tag, for the digest.
    pub fn digest_bytes(&self) -> [u8; 2] {
        [self.outcome.tag(), self.verdict().tag()]
    }
}

/// `EXPLAIN` `statement` once and count the allocations of that one call.
/// The caller has warmed the connection up, so one-time lazy state is not
/// billed to the statement.
pub fn measure(conn: &mut relate::Connection, statement: &str) -> Measurement {
    let explain = format!("EXPLAIN {statement}");
    reset_counts();
    reset_visits();
    let result = catch_unwind(AssertUnwindSafe(|| conn.query(&explain).map(|_| ())));
    let spent = allocs();
    let walk = walk_count();
    let outcome = match result {
        Ok(Ok(())) => Outcome::Planned,
        Ok(Err(relate::Error::Internal(_) | relate::Error::Storage(_) | relate::Error::Io(_))) => {
            Outcome::Failed
        }
        Ok(Err(_)) => Outcome::Rejected,
        Err(_) => Outcome::Panicked,
    };
    Measurement {
        len: statement.len(),
        allocs: spent,
        walk,
        outcome,
    }
}

/// Statements run once before any measuring, so lazily built engine state
/// is not charged to the first input.
const WARM_UP: &[&str] = &[
    "RETURN 1",
    "MATCH (n:L)-[:R]->(m) WHERE EXISTS { RETURN 1 } RETURN count(*)",
    "RETURN [x IN [1, 2] WHERE x > 1 | x] AS xs",
];

/// An in-memory connection, warmed up.
pub fn warm_connection() -> (relate::Database, relate::Connection) {
    let db = relate::Database::open(":memory:").expect("an in-memory store opens");
    let mut conn = db.connect().expect("a connection opens");
    for statement in WARM_UP {
        measure(&mut conn, statement);
    }
    (db, conn)
}

/// Fold `bytes` into a 64-bit FNV-1a hash.
pub fn fnv(mut hash: u64, bytes: &[u8]) -> u64 {
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// FNV-1a's offset basis, the empty hash.
pub const FNV_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

/// What the canary measures with: `allocs` allocations, and a build with
/// no walk counter.
fn counts(allocs: u64) -> Counts {
    Counts {
        allocs,
        walk: WalkCount::Visits(0),
    }
}

/// `allocs` allocations and `visits` walk visits.
fn counts_with_visits(allocs: u64, visits: u64) -> Counts {
    Counts {
        allocs,
        walk: WalkCount::Visits(visits),
    }
}

/// Statement lengths the canaries judge at.
const CANARY_LENS: [usize; 4] = [0, 1, 100, 4000];

/// The canary: the oracle logic against synthetic counts. A check that
/// cannot fail is no check; this fails the run if `judge` ever passes a
/// count over a bound, fails one under it, or lets a panic or an internal
/// failure by.
pub fn canary() {
    canary_allocs();
    canary_walk();
}

/// The allocation half of the canary.
fn canary_allocs() {
    for len in CANARY_LENS {
        let limit = bound(len);
        assert_eq!(judge(len, counts(limit), Outcome::Planned), Verdict::Within);
        assert_eq!(
            judge(len, counts(limit + 1), Outcome::Planned),
            Verdict::OverBound
        );
        assert_eq!(
            judge(len, counts(limit + 1), Outcome::Rejected),
            Verdict::OverBound
        );
        assert_eq!(judge(len, counts(0), Outcome::Rejected), Verdict::Within);
        assert_eq!(judge(len, counts(0), Outcome::Panicked), Verdict::Panicked);
        assert_eq!(judge(len, counts(0), Outcome::Failed), Verdict::Failed);
    }
    assert_eq!(bound(100), 200 * 100 + 50_000);
}

/// The walk half of the canary.
fn canary_walk() {
    for len in CANARY_LENS {
        let limit = walk_bound(len);
        assert_eq!(
            judge(len, counts_with_visits(0, limit), Outcome::Planned),
            Verdict::Within
        );
        assert_eq!(
            judge(len, counts_with_visits(0, limit + 1), Outcome::Planned),
            Verdict::OverWalk
        );
        assert_eq!(
            judge(len, counts_with_visits(0, limit + 1), Outcome::Rejected),
            Verdict::OverWalk
        );
        // A count over the allocation bound is reported as that, first.
        assert_eq!(
            judge(
                len,
                counts_with_visits(bound(len) + 1, limit + 1),
                Outcome::Planned
            ),
            Verdict::OverBound
        );
        // A build with no counter has no walk to judge.
        let uncounted = Counts {
            allocs: 0,
            walk: WalkCount::Uncounted,
        };
        assert_eq!(judge(len, uncounted, Outcome::Planned), Verdict::Within);
    }
}
