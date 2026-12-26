//! The terminal batch consumer (ADR-0682): the final `RETURN` of a
//! streaming statement hands each bounded batch of result rows to a
//! caller-supplied consumer instead of appending to the part's `Vec<Row>`.
//! The pull itself is the back-pressure: the terminal pulls the next batch
//! only after the consumer returns from the previous one, and a consumer
//! answering [`BatchFlow::Stop`] ends the walk (what that means for the
//! statement is stated there).

use std::cell::RefCell;

use relate_core::{Error, Result, Value};

/// Rows per result batch (ADR-0555's batch bound): the terminal's consumer
/// deliveries and the materialized path's replay chunking share the one
/// bound the inter-clause stream already batches by.
pub const BATCH_ROWS: usize = 1024;

/// What the consumer wants after a batch: the next one, or the end of the
/// walk. `Stop` is `RowStream::stop` for the statement: the terminal stops
/// its input stream and the statement fails with `Error::Cancelled`
/// (`"query cancelled"`), exactly as a cancelled token ends it. The one
/// exception is the replay of an auto-commit write that already committed:
/// its result carries the commit's bookmark, so `Stop` discards the rows
/// not yet sent and the statement returns `Ok` with its summary, as a
/// `DISCARD` after the commit does (ADR-0923).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchFlow {
    /// Hand over the next batch.
    Continue,
    /// End the walk; see the enum's doc for what that means for the
    /// statement.
    Stop,
}

/// The one replay loop (ADR-0682): feed a materialized result's rows to
/// `deliver` in [`BATCH_ROWS`] chunks, in order, without a second copy of
/// the rows. Returns [`BatchFlow::Stop`] as soon as `deliver` answers it
/// (the rest of the rows are dropped undelivered) and
/// [`BatchFlow::Continue`] when every row was handed over. What a `Stop`
/// means for the statement is [`BatchFlow`]'s, applied by the caller.
pub fn replay_rows(
    rows: Vec<Vec<Value>>,
    mut deliver: impl FnMut(Vec<Vec<Value>>) -> Result<BatchFlow>,
) -> Result<BatchFlow> {
    let mut rows = rows.into_iter();
    loop {
        let batch: Vec<Vec<Value>> = rows.by_ref().take(BATCH_ROWS).collect();
        if batch.is_empty() {
            return Ok(BatchFlow::Continue);
        }
        if matches!(deliver(batch)?, BatchFlow::Stop) {
            return Ok(BatchFlow::Stop);
        }
    }
}

/// The caller-supplied sink for a streaming statement's result (ADR-0682).
/// The engine calls [`RowConsumer::columns`] exactly once, before the first
/// batch (a `RETURN *` learns its columns only at its first batch, so the
/// columns may arrive together with it), then [`RowConsumer::batch`] once
/// per bounded batch of result rows, in row order. The consumer runs on the
/// statement's own thread — the connection's query worker, or the caller's
/// thread where the statement itself runs inline — never concurrently with
/// the pull that produced the batch.
///
/// `Send`: the statement runs on the connection's worker thread, so the
/// consumer crosses to it.
pub trait RowConsumer: Send {
    /// The result columns, once, before the first batch.
    fn columns(&mut self, columns: &[String]) -> Result<()>;
    /// One bounded batch of result rows, never more than [`BATCH_ROWS`]:
    /// each row carries one value per announced column, in the columns
    /// announcement's order.
    fn batch(&mut self, rows: Vec<Vec<relate_core::Value>>) -> Result<BatchFlow>;
}

/// Outcome of delivering one batch through [`StreamSink::batch_step`]:
/// keep pulling, stop cleanly because the engine row cap was reached
/// (ADR-1044), or cancel because the consumer answered [`BatchFlow::Stop`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SinkStep {
    Continue,
    CapReached,
    Cancelled,
}

/// Active engine row-cap state (ADR-1044): owned inside `Option<RowCap>` so
/// an uncapped [`StreamSink`] carries no cap counters at all.
#[derive(Clone, Copy, Debug)]
struct RowCap {
    remaining: usize,
    truncated: bool,
}

/// The engine-side handle a statement carries for its consumer: wraps the
/// caller's [`RowConsumer`] with whether it has been engaged (columns were
/// announced), and an optional engine-level row cap (ADR-1044) that stops
/// streaming cleanly once `cap` rows have been delivered and a further row
/// arrives.
pub struct StreamSink<'a> {
    consumer: &'a mut dyn RowConsumer,
    engaged: bool,
    cap: Option<RowCap>,
}

impl<'a> StreamSink<'a> {
    /// Wrap the caller's consumer for one statement with no row cap.
    pub fn new(consumer: &'a mut dyn RowConsumer) -> Self {
        Self::with_row_cap(consumer, None)
    }

    /// Wrap the caller's consumer with an optional engine-level row cap
    /// (ADR-1044).
    pub fn with_row_cap(consumer: &'a mut dyn RowConsumer, row_cap: Option<usize>) -> Self {
        Self {
            consumer,
            engaged: false,
            cap: row_cap.map(|remaining| RowCap {
                remaining,
                truncated: false,
            }),
        }
    }

    /// Whether the columns announcement went out: the streaming terminal
    /// engaged the consumer, so its `QueryResult` carries no rows.
    pub fn engaged(&self) -> bool {
        self.engaged
    }

    /// Whether at least one row was dropped because the row cap was reached
    /// (ADR-1044).
    pub fn truncated(&self) -> bool {
        self.cap.is_some_and(|c| c.truncated)
    }

    /// Batch flush threshold for push-style streaming scans (ADR-1044):
    /// `BATCH_ROWS` when uncapped, or `BATCH_ROWS.min(cap + 1)` so a small
    /// cap observes the `(cap + 1)`-th row and stops immediately without
    /// buffering a full 1,024-row batch.
    pub(crate) fn flush_threshold(&self) -> usize {
        self.cap.map_or(BATCH_ROWS, |c| {
            BATCH_ROWS.min(c.remaining.saturating_add(1))
        })
    }

    /// Announce the columns, once. Marks the sink engaged.
    pub(crate) fn columns(&mut self, columns: &[String]) -> Result<()> {
        self.engaged = true;
        self.consumer.columns(columns)
    }

    /// Hand over one batch, enforcing `cap` when set (ADR-1044).
    /// Marks the sink engaged.
    pub(crate) fn batch_step(
        &mut self,
        mut rows: Vec<Vec<relate_core::Value>>,
    ) -> Result<SinkStep> {
        self.engaged = true;
        let capped = if let Some(cap) = &mut self.cap {
            if rows.len() > cap.remaining {
                rows.truncate(cap.remaining);
                cap.remaining = 0;
                cap.truncated = true;
                true
            } else {
                cap.remaining -= rows.len();
                false
            }
        } else {
            false
        };
        let flow = if rows.is_empty() && capped {
            BatchFlow::Continue
        } else {
            self.consumer.batch(rows)?
        };
        Ok(match (flow, capped) {
            (BatchFlow::Stop, _) => SinkStep::Cancelled,
            (BatchFlow::Continue, true) => SinkStep::CapReached,
            (BatchFlow::Continue, false) => SinkStep::Continue,
        })
    }
}

/// The statement's batch hand-off as a shared handle (ADR-1055): the
/// terminal `RETURN` and a `MATCH` walk feeding it both deliver through
/// the one [`StreamSink`], never at the same moment — the walk finishes
/// before the terminal runs — so a re-entrant borrow is an invariant break
/// and reports as an internal error rather than a panic.
pub(crate) struct StreamOut<'s, 'a> {
    sink: RefCell<&'s mut StreamSink<'a>>,
}

impl<'s, 'a> StreamOut<'s, 'a> {
    pub(crate) fn new(sink: &'s mut StreamSink<'a>) -> Self {
        Self {
            sink: RefCell::new(sink),
        }
    }

    /// Run `deliver` over the sink.
    pub(crate) fn with<R>(
        &self,
        deliver: impl FnOnce(&mut StreamSink<'a>) -> Result<R>,
    ) -> Result<R> {
        let mut sink = self
            .sink
            .try_borrow_mut()
            .map_err(|_| Error::internal("the stream sink was entered twice"))?;
        deliver(&mut sink)
    }
}

/// What a `MATCH` walk's streaming sink needs of the statement's batch
/// hand-off, object-safe so the context carries it without naming the
/// sink's lifetimes ([`StreamOut`] is the one implementation).
pub(crate) trait BatchOut {
    /// Whether the columns announcement already went out.
    fn engaged(&self) -> Result<bool>;
    /// [`StreamSink::flush_threshold`].
    fn flush_threshold(&self) -> Result<usize>;
    /// [`StreamSink::columns`].
    fn columns(&self, columns: &[String]) -> Result<()>;
    /// [`StreamSink::batch_step`].
    fn batch_step(&self, rows: Vec<Vec<Value>>) -> Result<SinkStep>;
}

impl BatchOut for StreamOut<'_, '_> {
    fn engaged(&self) -> Result<bool> {
        self.with(|sink| Ok(sink.engaged()))
    }

    fn flush_threshold(&self) -> Result<usize> {
        self.with(|sink| Ok(sink.flush_threshold()))
    }

    fn columns(&self, columns: &[String]) -> Result<()> {
        self.with(|sink| sink.columns(columns))
    }

    fn batch_step(&self, rows: Vec<Vec<Value>>) -> Result<SinkStep> {
        self.with(|sink| sink.batch_step(rows))
    }
}
