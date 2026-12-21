//! The exact work counts of one execution (ADR-0992): heap allocations,
//! bytes requested, and `db_hits`, taken around a single untimed
//! execution of each query after one untimed warm-up.
//!
//! The counts come from `relate_test_support::counting_alloc`, which reads
//! zero unless the binary installs [`relate_test_support::counting_alloc::Counting`] as its global allocator —
//! the `perf-det` binary does, `query-latency` does not, so the timed suite
//! never pays for the counting. The regime is one query worker
//! (`RELATE_QUERY_THREADS=1`): with several workers the count moves by a few
//! allocations between runs, so [`require_single_worker`] refuses anything
//! else. No watchdog thread runs inside the window; the caller bounds the
//! whole process with a timebox.

use relate::Connection;
use relate_test_support::counting_alloc;
use serde::{Deserialize, Serialize};

use crate::report::{build_kind, started_unix};
use crate::run::profile_db_hits;
use crate::workload::{Query, ScaleFactor};
use crate::Result;

/// Bumped when a field changes meaning or disappears.
pub const COUNTS_SCHEMA: u32 = 1;

/// The exact counts of one query's checked execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryCounts {
    pub qid: u32,
    pub query_sha256: String,
    /// Rows the counted execution returned.
    pub rows: usize,
    /// Store reads, the `PROFILE` plan tree's `db_hits` summed.
    pub db_hits: u64,
    /// Heap allocations (allocations and reallocations) of one execution.
    pub allocs: u64,
    /// Bytes those allocations requested.
    pub alloc_bytes: u64,
}

/// The counts of a whole run, one file per operating system and
/// architecture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CountsReport {
    pub schema: u32,
    pub workload: String,
    pub sf: String,
    pub os: String,
    pub arch: String,
    pub build: String,
    pub started_unix: u64,
    pub queries: Vec<QueryCounts>,
}

impl CountsReport {
    pub fn new(sf: ScaleFactor, queries: Vec<QueryCounts>) -> Self {
        Self {
            schema: COUNTS_SCHEMA,
            workload: crate::workload::NAME.into(),
            sf: sf.as_str().into(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            build: build_kind().into(),
            started_unix: started_unix(),
            queries,
        }
    }
}

/// Refuse a run that is not pinned to one query worker: the counts of a
/// multi-worker run are not exact.
pub fn require_single_worker() -> Result<()> {
    single_worker(relate_core::resolve_query_threads())
}

fn single_worker(workers: usize) -> Result<()> {
    match workers {
        1 => Ok(()),
        n => Err(format!(
            "{} must resolve to 1 worker for exact counts (got {n})",
            relate_core::QUERY_THREADS_ENV
        )),
    }
}

/// Count `q`: a `PROFILE` execution for `db_hits` and the row count, one
/// untimed plain warm-up, then one plain execution inside the counting
/// window.
pub fn count_query(conn: &mut Connection, q: &Query) -> Result<QueryCounts> {
    let profiled = conn
        .query(&q.profile_text())
        .map_err(|e| format!("q{}: {e}", q.qid))?;
    let db_hits = profile_db_hits(&profiled)?;
    let profiled_rows = profiled.rows.len();
    drop(profiled);
    drop(
        conn.query(&q.text)
            .map_err(|e| format!("q{}: {e}", q.qid))?,
    );
    counting_alloc::reset_counts();
    let result = conn
        .query(&q.text)
        .map_err(|e| format!("q{}: {e}", q.qid))?;
    let (allocs, alloc_bytes) = (counting_alloc::allocs(), counting_alloc::alloc_bytes());
    // The checked (PROFILE) execution and the counted one must agree on the
    // answer's size, and a window that counted nothing means the counting
    // allocator is not installed: either way the numbers mean nothing.
    if result.rows.len() != profiled_rows {
        return Err(format!(
            "q{}: the counted execution returned {} rows, the PROFILE execution {profiled_rows}",
            q.qid,
            result.rows.len()
        ));
    }
    if allocs == 0 {
        return Err(format!(
            "q{}: the counting window saw no allocation; is the counting allocator installed?",
            q.qid
        ));
    }
    Ok(QueryCounts {
        qid: q.qid,
        query_sha256: q.sha256.clone(),
        rows: profiled_rows,
        db_hits,
        allocs,
        alloc_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_worker_is_accepted_and_the_refusal_names_the_variable() {
        assert!(single_worker(1).is_ok());
        let refusal = single_worker(4).unwrap_err();
        assert!(refusal.contains("RELATE_QUERY_THREADS") && refusal.contains("got 4"));
    }

    #[test]
    fn counts_round_trip_through_json() {
        let report = CountsReport::new(
            ScaleFactor::Sf0_1,
            vec![QueryCounts {
                qid: 3,
                query_sha256: "ab".into(),
                rows: 2,
                db_hits: 10,
                allocs: 7,
                alloc_bytes: 99,
            }],
        );
        let text = serde_json::to_string(&report).unwrap();
        assert_eq!(serde_json::from_str::<CountsReport>(&text).unwrap(), report);
    }
}
