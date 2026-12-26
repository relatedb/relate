//! The terminal `RETURN`'s streaming form (ADR-0682, ADR-1047): the shapes
//! that stream, the facts the terminal projects under, and the loop that
//! pulls bounded batches, cuts the page, projects and hands the cells to the
//! consumer.

use relate_core::{Error, Result};
use relate_ir::Clause;

use crate::consumer::{SinkStep, StreamSink};
use crate::ctx::ExecCtx;
use crate::eval::page_bounds_are_row_invariant;
use crate::row::Row;

use super::classification::{ProjectionClass, ProjectionFields};
use super::order::{PageBounds, PageCursor};
use super::project::{project_classed, projection_result_columns, ProjectionInput, RowSource};
use super::scope::Scope;
use super::stream::RowStream;
use super::{materialize_rows_strict, QueryResult, RowFeed};

/// The terminal `RETURN`'s own projection facts as one borrowed bundle —
/// the classification ([`classed`]'s one construction, its item list the
/// class's own), the scope it runs under, and the clause list its
/// column announcement reads — so the streaming terminal's signature
/// names the facts instead of carrying eight positionals.
pub(crate) struct TerminalProjection<'a> {
    /// The class of the clause with its `SKIP`/`LIMIT` taken off: a batch
    /// projects with no paging of its own, so the page cannot apply once
    /// per batch.
    pub(crate) class: ProjectionClass<'a>,
    /// The clause's page, resolved once and applied across the batches.
    pub(crate) page: PageBounds,
    pub(crate) scope: Scope<'a>,
    pub(crate) clauses: &'a [Clause],
}

/// The terminal `RETURN`'s streaming form (ADR-0682): pull the input one
/// bounded batch at a time, project it, and hand the result cells to the
/// consumer instead of landing them in the part's `Vec<Row>`. The pull is
/// the back-pressure — the next batch is pulled only after the consumer
/// returns — and a consumer answering [`BatchFlow::Stop`] stops the stream
/// and cancels the statement (`Error::Cancelled`, `"query cancelled"`).
///
/// Only a streaming shape reaches here (the dispatcher's gate): no
/// aggregation, `DISTINCT` or `ORDER BY`, and a `SKIP`/`LIMIT` only when its
/// bounds are row-invariant. Each batch projects with no paging of its own;
/// the page is one window carried across the pulled batches (it cuts each
/// batch before projection), and the pull ends once the limit is met. The columns are announced once,
/// with the first batch — a `RETURN *` learns them from its first row (the
/// star-excluded VALUE bindings never join them), so they cannot go out
/// earlier — or alone when the answer is empty. The returned result
/// carries the columns and the view's own stats but no rows: the consumer
/// has them.
pub(crate) fn stream_terminal_return(
    ctx: ExecCtx<'_>,
    mut stream: RowStream<'_>,
    sink: &mut StreamSink<'_>,
    terminal: &TerminalProjection<'_>,
    rows_from: RowSource,
) -> Result<QueryResult> {
    let graph = ctx.graph;
    let TerminalProjection {
        class,
        page,
        scope,
        clauses,
    } = terminal;
    let announce = |sink: &mut StreamSink<'_>, rows: &[Row]| -> Result<Vec<String>> {
        let announced =
            projection_result_columns(graph, class.fields.items, rows, clauses, *scope)?;
        // A `MATCH` streaming into the same hand-off (ADR-1055) announced
        // them before its first batch: the terminal then only names them.
        if !sink.engaged() {
            sink.columns(&announced)?;
        }
        Ok(announced)
    };
    // The page window (a row-invariant `SKIP`/`LIMIT` streams, `streams_terminal`):
    // the bounds resolve once, the skipped rows drop as they pass and the pull
    // ends at the limit, so a paged answer holds one batch like an unpaged one.
    let mut window = PageCursor::new(*page);
    let mut columns: Option<Vec<String>> = None;
    loop {
        if window.is_exhausted() {
            break;
        }
        let Some(batch) = stream.next_batch()? else {
            break;
        };
        // The page cuts the batch before it projects: a row outside the page
        // is never evaluated, so an error in one (`10 / i` at `i = 0`) cannot
        // fail an answer the materialized terminal gives.
        let mut batch = batch.into_vec();
        batch.retain(|_| window.admit());
        if batch.is_empty() {
            continue;
        }
        let input = match rows_from {
            RowSource::Bindings => ProjectionInput::Feed(RowFeed::Held(RowStream::held(batch))),
            RowSource::SinkProjected => ProjectionInput::SinkProjected(batch),
            RowSource::SinkLanded(_) => {
                return Err(Error::internal(
                    "a landed sink reached the streaming terminal",
                ))
            }
        };
        let mut rows = project_classed(ctx, class, input, true, scope.import_row())?;
        let announced = match columns.take() {
            Some(announced) => announced,
            None => announce(sink, &rows)?,
        };
        let cells = materialize_rows_strict(&mut rows, &announced)?;
        columns = Some(announced);
        if cells.is_empty() {
            continue;
        }
        // ADR-0691: the streamed cells cross the same expansion check the
        // materialized result does, one batch at a time (a batch's memo
        // lives only while the batch does).
        graph.check_result_expansion(&cells)?;
        match sink.batch_step(cells)? {
            SinkStep::Continue => {}
            SinkStep::CapReached => {
                // Engine row cap reached (ADR-1044): stop pulling from the
                // input stream and finish cleanly with the rows delivered so far.
                stream.stop()?;
                break;
            }
            SinkStep::Cancelled => {
                // The consumer's early exit is the stream's: stop the walk
                // (a completing source still runs out its own work), then
                // cancel the statement.
                stream.stop()?;
                return Err(Error::cancelled());
            }
        }
    }
    if window.is_exhausted() {
        // The limit was met before the input ran out: stop the walk.
        stream.stop()?;
    }
    let columns = match columns {
        Some(columns) => columns,
        // An empty answer still announces its columns once.
        None => announce(sink, &[])?,
    };
    Ok(QueryResult::intermediate(
        columns,
        Vec::new(),
        graph.stats(),
    ))
}

/// Whether a projection only maps rows: no aggregation, `DISTINCT`,
/// `ORDER BY`, `SKIP` or `LIMIT`, so each input row yields at most one
/// output row independent of every other and the clause can run on a stream
/// of bounded batches (a `WHERE` filters per row and streams). The
/// complement — the breakers — keep the held path.
pub(crate) fn maps_each_row(fields: &ProjectionFields<'_>) -> bool {
    streams_terminal(fields) && fields.skip.is_none() && fields.limit.is_none()
}

/// Whether a terminal `RETURN` streams its input to a batch consumer: it
/// maps each row ([`maps_each_row`]'s shape) or additionally pages it with
/// a row-invariant `SKIP`/`LIMIT`, which the streaming terminal applies as
/// a window over the batches it pulls and ends the pull at the limit. A
/// bound that differs per evaluation (`rand()`) keeps the materialized
/// terminal, which resolves it once over the projection.
pub(crate) fn streams_terminal(fields: &ProjectionFields<'_>) -> bool {
    !fields.distinct
        && fields.group_by.is_none()
        && fields.order.is_empty()
        && !fields.items_aggregate()
        && !fields.subclause_aggregates()
        && page_bounds_are_row_invariant(fields.skip, fields.limit)
}

#[cfg(test)]
#[path = "project_maps_each_row_tests.rs"]
mod maps_each_row_tests;
