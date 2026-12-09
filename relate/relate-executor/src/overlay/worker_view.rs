//! `Send + Sync` read-only snapshot projection of [`ExecGraph`] for parallel
//! morsel workers.
//!
//! [`ExecGraph`] itself is `!Sync` because it holds `Cell`/`OnceCell` counters
//! and an optional `&RefCell<WriteScratch>` write overlay. When no pending
//! writes exist, [`ExecGraph::shared_read_view`] extracts the immutable,
//! thread-safe fields into [`SharedReadView`], which workers materialize into
//! independent stack-local [`ExecGraph`] views.

use std::cell::{Cell, RefCell};

use relate_core::{CancelToken, TransactionClock};

use crate::csv::CsvReader;
use crate::exec::kernels::construct_memo::ConstructMemos;
use crate::graph::{Graph, SchemaSnapshot};

use super::budget::{ExpressionBudgetCounter, MemoLive, NestedEvalCounter};
use super::spelled::SpelledNames;
use super::value_frame::ActiveValueStack;
use super::ExecGraph;

/// Immutable, `Send + Sync` read-only view of a committed MVCC snapshot,
/// derived from an [`ExecGraph`] with no pending writes.
#[derive(Clone)]
pub(crate) struct SharedReadView<'a> {
    base: &'a Graph,
    schema: Option<&'a SchemaSnapshot>,
    pinned_ts: u64,
    cancel: Option<&'a CancelToken>,
    expression_limit: Option<u64>,
    memo_live: MemoLive,
    ontology_document: Option<&'a str>,
    transaction_clock: Option<TransactionClock>,
}

const _: () = {
    fn assert_send_sync<T: Send + Sync>() {}
    fn check() {
        assert_send_sync::<SharedReadView<'_>>();
    }
    let _ = check;
};

impl<'a> SharedReadView<'a> {
    /// Materialize a stack-local [`ExecGraph`] for one worker thread with
    /// fresh `!Sync` per-worker counters and the pre-resolved property store.
    pub(crate) fn materialize(&self) -> ExecGraph<'a> {
        let promoted_memo = std::rc::Rc::new(RefCell::new(crate::graph::PointMemo::default()));
        ExecGraph {
            base: self.base,
            schema: self.schema,
            scratch: None,
            pinned_ts: self.pinned_ts,
            cancel: self.cancel,
            cancel_ticks: Cell::new(0),
            nested_evals: NestedEvalCounter::new(self.base.nested_eval_budget()),
            expression_budget: ExpressionBudgetCounter::default(),
            expression_limit: self.expression_limit,
            construct_memos: ConstructMemos::new(self.memo_live.clone()),
            memo_live: self.memo_live.clone(),
            ontology_document: self.ontology_document,
            transaction_clock: self.transaction_clock,
            csv: CsvReader::new(self.base.csv_policy()),
            spelled: SpelledNames::default(),
            active_values: ActiveValueStack::default(),
            promoted_memo: std::rc::Rc::clone(&promoted_memo),
            _memo_charge: crate::graph::MemoCharge::new(self.base, promoted_memo),
        }
    }
}

impl<'a> ExecGraph<'a> {
    /// Project this view into a `Send + Sync` [`SharedReadView`] for parallel
    /// read-only workers, or return `None` when uncommitted writes exist in
    /// the overlay scratch.
    ///
    /// Pre-resolves the attached property store once on the coordinator before
    /// spawning workers so workers never race on lazy store resolution.
    pub(crate) fn shared_read_view(&self) -> Option<SharedReadView<'a>> {
        if !self.has_no_pending_writes() {
            return None;
        }
        Some(SharedReadView {
            base: self.base,
            schema: self.schema,
            pinned_ts: self.snapshot_ts(),
            cancel: self.cancel,
            expression_limit: self.expression_limit,
            memo_live: self.memo_live.clone(),
            ontology_document: self.ontology_document,
            transaction_clock: self.transaction_clock,
        })
    }

    /// Bytes recorded in this view's expression construction telemetry counter.
    pub(crate) fn expression_budget_bytes(&self) -> u64 {
        self.expression_budget.bytes()
    }

    /// Fold `bytes` of worker expression construction telemetry back into this
    /// coordinator view.
    pub(crate) fn record_expression_bytes(&self, bytes: u64) {
        self.expression_budget.record(bytes);
    }
}
