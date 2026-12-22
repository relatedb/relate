//! The run's reference health (REL8-4188): what the harness did about a
//! reference query it could not wait for, counted where it happens and judged
//! once at the end. The nightly stays report-only for diffs (ADR-0176), but
//! three things are never silent:
//!
//! - a timebox that abandons a reference statement ([`record_timebox`]);
//! - a stream stopped at the row budget ([`record_row_budget_stop`]);
//! - a failed `TERMINATE TRANSACTIONS` ([`record_termination_failure`]): the
//!   abandoned statement keeps running on the reference, which is how one
//!   dataset once buffered 16 GB. Two in one run fail it.
//!
//! The run also fails when inconclusive records (timebox or row budget) pass
//! [`MAX_INCONCLUSIVE_PERCENT`] of the statements that reached the reference,
//! so the suite cannot drift into "everything inconclusive" and stay green.

use std::sync::atomic::{AtomicUsize, Ordering};

use crate::record::Summary;

/// Failed terminations that fail the run: one is a flake or a statement that
/// finished first, two in one run is a broken cleanup path.
pub const MAX_TERMINATION_FAILURES: usize = 1;

/// Inconclusive records, as a percentage of the statements that reached the
/// reference (everything but skips and setup failures), above which the run
/// fails. The nightly's measured share is about 1% (one statement in the
/// contact-tracing dataset); 10% leaves room for a few slow statements and
/// catches a reference that stopped answering.
pub const MAX_INCONCLUSIVE_PERCENT: usize = 10;

static TIMEBOXES: AtomicUsize = AtomicUsize::new(0);
static ROW_BUDGET_STOPS: AtomicUsize = AtomicUsize::new(0);
static TERMINATION_FAILURES: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn record_timebox() {
    TIMEBOXES.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn record_row_budget_stop() {
    ROW_BUDGET_STOPS.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn record_termination_failure() {
    TERMINATION_FAILURES.fetch_add(1, Ordering::Relaxed);
}

/// What the run counted, read once at the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Health {
    pub timeboxes: usize,
    pub row_budget_stops: usize,
    pub termination_failures: usize,
}

pub fn snapshot() -> Health {
    Health {
        timeboxes: TIMEBOXES.load(Ordering::Relaxed),
        row_budget_stops: ROW_BUDGET_STOPS.load(Ordering::Relaxed),
        termination_failures: TERMINATION_FAILURES.load(Ordering::Relaxed),
    }
}

impl Health {
    /// The line the report and the log carry.
    pub fn line(&self) -> String {
        format!(
            "reference health: {} statements hit the timebox, {} answers stopped at the row budget, \
             {} failed terminations",
            self.timeboxes, self.row_budget_stops, self.termination_failures
        )
    }
}

/// The run's reference-health verdict: `Err` carries the failure with its
/// remediation block (rule, fix, escalation).
pub fn verdict(health: &Health, summary: &Summary) -> Result<(), String> {
    use relate_test_support::remediation::with_block;
    if health.termination_failures > MAX_TERMINATION_FAILURES {
        return Err(with_block(
            &format!(
                "{} of the reference's TERMINATE TRANSACTIONS calls failed",
                health.termination_failures
            ),
            "graph-examples reference health",
            "an abandoned reference statement that is not terminated keeps running and streaming, and the harness buffers it; a cleanup that always fails is how one dataset reached 16 GB (REL8-4188).",
            "read the `terminating the abandoned transaction failed` lines in the run log: the reference rejected the statement (a Cypher or version change: fix `TERMINATION_STATEMENT` in reference.rs) or was unreachable.",
            "the statement itself is valid on the pinned reference image and the call still fails: file an infra ticket naming the image digest; never raise MAX_TERMINATION_FAILURES to pass.",
        ));
    }
    let inconclusive = summary.inconclusive();
    let reached = summary.reached_reference();
    if reached > 0 && inconclusive * 100 > reached * MAX_INCONCLUSIVE_PERCENT {
        return Err(with_block(
            &format!(
                "{inconclusive} of {reached} statements that reached the reference were inconclusive \
                 (limit {MAX_INCONCLUSIVE_PERCENT}%)"
            ),
            "graph-examples inconclusive budget",
            "an inconclusive statement is compared against nothing; with too many the suite stays green while testing nothing.",
            "the INCONCLUSIVE lines in report.txt name each statement and why (timebox or row budget): find the slow or unbounded reference query and bound it in the adoc corpus or raise the per-query budget for that statement, not the percentage.",
            "the reference is slower than the budgets by design (a larger image or runner): decide that with the owner, then change the budget knobs in the workflow, never MAX_INCONCLUSIVE_PERCENT alone.",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::fixtures::{executed_record, statement_record};
    use crate::record::{ExecutedOutcome, SkipReason, StatementOutcome};

    fn summary(inconclusive: usize, passed: usize, skipped: usize) -> Summary {
        let mut records = Vec::new();
        records.extend(
            (0..inconclusive)
                .map(|_| statement_record(StatementOutcome::InconclusiveTimebox("t".into()))),
        );
        records.extend((0..passed).map(|_| executed_record(ExecutedOutcome::Pass, 1.0)));
        records.extend(
            (0..skipped).map(|_| statement_record(StatementOutcome::Skipped(SkipReason::Gds))),
        );
        Summary::of(&records)
    }

    const CLEAN: Health = Health {
        timeboxes: 0,
        row_budget_stops: 0,
        termination_failures: 0,
    };

    #[test]
    fn a_healthy_run_passes() {
        assert!(verdict(&CLEAN, &summary(1, 99, 10)).is_ok());
    }

    #[test]
    fn one_failed_termination_is_reported_two_fail_the_run() {
        let one = Health {
            termination_failures: 1,
            ..CLEAN
        };
        assert!(verdict(&one, &summary(0, 10, 0)).is_ok());
        let two = Health {
            termination_failures: 2,
            ..CLEAN
        };
        let err = verdict(&two, &summary(0, 10, 0)).unwrap_err();
        relate_test_support::remediation::assert_block(&err);
        assert!(err.contains("TERMINATE TRANSACTIONS"), "{err}");
    }

    #[test]
    fn too_many_inconclusive_statements_fail_the_run_with_the_remediation_block() {
        // 11 of 100 reached (skips do not count) is over 10%.
        let err = verdict(&CLEAN, &summary(11, 89, 50)).unwrap_err();
        relate_test_support::remediation::assert_block(&err);
        assert!(err.contains("11 of 100"), "{err}");
        assert!(
            verdict(&CLEAN, &summary(10, 90, 50)).is_ok(),
            "exactly 10% passes"
        );
    }

    #[test]
    fn the_line_reports_every_counter() {
        let line = Health {
            timeboxes: 3,
            row_budget_stops: 2,
            termination_failures: 1,
        }
        .line();
        assert!(line.contains("3 statements hit the timebox"), "{line}");
        assert!(
            line.contains("2 answers stopped at the row budget"),
            "{line}"
        );
        assert!(line.contains("1 failed terminations"), "{line}");
    }
}
