//! The streaming sink of a `MATCH` feeding the terminal `RETURN` (ADR-1055):
//! the walk's rows are paged, projected and handed to the statement's batch
//! consumer as they are produced, so the answer is never held. It is one more
//! [`RowFold`] beside the bounded sinks of [`super::match_consumer`], opened
//! at the same barrier probe.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

use relate_core::{Error, Result, Value};
use relate_ir::Clause;

use crate::consumer::{BatchOut, SinkStep};
use crate::ctx::ExecCtx;
use crate::overlay::ExecGraph;
use crate::row::Row;

use super::classification::ProjectionFields;
use super::match_chain::{Landing, LandingKind};
use super::match_clause::charge_and_fold;
use super::materialize_rows_strict;
use super::order::{resolve_page_bounds, PageBounds, PageCursor};
use super::pattern_policies::RowFold;
use super::project::{materialize_entities, RowSource};
use super::sink::{finish_match_row, streaming_sink_projection, SinkProjection};
use super::stream_terminal::streams_terminal;

/// The page and the one batch of projected rows the sink holds between two
/// hand-offs.
struct Pending {
    /// The page's state; the engine row cap (ADR-1044) spends it too.
    page: PageCursor,
    rows: Vec<Row>,
}

/// Pages, projects and delivers a `MATCH`'s rows in batches of at most the
/// consumer's flush threshold; it retains one batch.
pub(crate) struct StreamingSink<'a> {
    out: &'a dyn BatchOut,
    projection: SinkProjection<'a>,
    params: &'a BTreeMap<String, Value>,
    columns: Vec<String>,
    flush_at: usize,
    pending: RefCell<Pending>,
    offered: Cell<u64>,
}

impl<'a> StreamingSink<'a> {
    /// The sink for `next` when it is the statement's terminal `RETURN` and
    /// streams ([`streams_terminal`]) in the named form the bounded sinks
    /// admit; `None` declines and the rows collect as before. A provably
    /// empty page opens the count-only sink: no row needs projecting.
    pub(crate) fn open(
        ctx: ExecCtx<'a>,
        next: &'a Clause,
        projection: &mut Option<SinkProjection<'a>>,
    ) -> Result<Option<super::match_consumer::Sink<'a>>> {
        let Some(out) = ctx.stream_into(next) else {
            return Ok(None);
        };
        if stream_match_disabled() {
            return Ok(None);
        }
        let Some(fields) = ProjectionFields::from_clause(next) else {
            return Ok(None);
        };
        if !streams_terminal(&fields) {
            return Ok(None);
        }
        // The caller's projection is the unpaged clause's; a paged clause
        // has none (the projection path owns that page), so it is built here.
        let Some(projection) = projection
            .take()
            .or_else(|| streaming_sink_projection(ctx.graph, next))
        else {
            return Ok(None);
        };
        #[cfg(test)]
        STREAM_SINKS_OPENED.with(|opened| opened.set(opened.get() + 1));
        let bounds = resolve_page_bounds(ctx.graph, ctx.params, fields.skip, fields.limit)?;
        if bounds.answers_nothing() {
            return Ok(Some(super::match_consumer::Sink::count_only()));
        }
        // The named form only (a `*` item has no sink projection): the
        // columns are the projection's own names.
        let columns = projection.item_names().to_vec();
        let flush_at = out.flush_threshold()?;
        Ok(Some(super::match_consumer::Sink::Streaming(Self {
            out,
            projection,
            params: ctx.params,
            columns,
            flush_at,
            pending: RefCell::new(Pending {
                page: PageCursor::new(bounds),
                rows: Vec::new(),
            }),
            offered: Cell::new(0),
        })))
    }

    /// Deliver the held batch: announce the columns first when nothing has
    /// gone out, then hand the cells over (ADR-0691's expansion check, then
    /// the cap and the consumer's answer).
    fn flush(&self, graph: &ExecGraph<'_>, pending: &mut Pending) -> Result<()> {
        if pending.rows.is_empty() {
            return Ok(());
        }
        graph.check_cancelled()?;
        let mut rows = std::mem::take(&mut pending.rows);
        materialize_entities(graph, &mut rows);
        let cells = materialize_rows_strict(&mut rows, &self.columns)?;
        graph.check_result_expansion(&cells)?;
        if !self.out.engaged()? {
            self.out.columns(&self.columns)?;
        }
        match self.out.batch_step(cells)? {
            SinkStep::Continue => Ok(()),
            SinkStep::CapReached => {
                // The cap ends the stream as a spent limit does.
                pending.page = PageCursor::new(PageBounds {
                    skip: 0,
                    limit: Some(0),
                });
                Ok(())
            }
            SinkStep::Cancelled => Err(Error::cancelled()),
        }
    }

    /// Deliver what is left and land no rows: the consumer has them.
    pub(crate) fn finish(self, graph: &ExecGraph<'_>) -> Result<Landing<'a>> {
        self.flush(graph, &mut self.pending.borrow_mut())?;
        Ok(Landing {
            offered: self.offered.get(),
            consumed: 0,
            kind: LandingKind::Rows {
                rows: Vec::new(),
                source: RowSource::Bindings,
            },
        })
    }
}

impl RowFold for StreamingSink<'_> {
    fn offer(&self, graph: &ExecGraph<'_>, row: Row) -> Result<()> {
        self.offered.set(self.offered.get() + 1);
        let mut pending = self.pending.borrow_mut();
        if pending.page.is_exhausted() {
            return Ok(());
        }
        // The page cuts before the row projects: a row outside it is never
        // evaluated, so an error in one cannot fail an answer the
        // materialized terminal gives (ADR-1047).
        if !pending.page.admit() {
            return Ok(());
        }
        let projected = finish_match_row(graph, &row, &self.projection, self.params)?;
        pending.rows.push(projected);
        if pending.rows.len() >= self.flush_at {
            self.flush(graph, &mut pending)?;
        }
        Ok(())
    }

    fn offer_container(&self, graph: &ExecGraph<'_>, rows: Vec<Row>) -> Result<()> {
        charge_and_fold(self, graph, rows)
    }

    fn page_bound(&self) -> Option<usize> {
        self.pending.borrow().page.remaining_slots()
    }
}

/// The off switch (ADR-1010): the differential test runs the collected form.
pub(super) fn stream_match_disabled() -> bool {
    #[cfg(test)]
    {
        STREAM_MATCH_DISABLED.with(Cell::get)
    }
    #[cfg(not(test))]
    {
        false
    }
}

#[cfg(test)]
thread_local! {
    /// Test hook: while set on this thread, no `MATCH` streams into the
    /// consumer.
    static STREAM_MATCH_DISABLED: Cell<bool> = const { Cell::new(false) };
    /// Test counter: the streaming sinks opened on this thread, so a test
    /// pins which statements take the route and which decline it.
    pub(super) static STREAM_SINKS_OPENED: Cell<usize> = const { Cell::new(0) };
}

/// Run `f` with no `MATCH` streaming into the consumer — the differential's
/// collected form.
#[cfg(test)]
pub(super) fn with_stream_match_disabled<R>(f: impl FnOnce() -> R) -> R {
    super::test_support::with_flag_disabled(&STREAM_MATCH_DISABLED, f)
}
