//! The inter-clause boundary's pull stream (ADR-0660): [`RowStream`], the one
//! input every clause arm receives, pulling bounded [`RowBatch`]es. A
//! generator spine ([`StreamedFeed`], in `feed.rs`) is a source of that same
//! stream — the dispatcher parks a fused generator in the stream slot itself,
//! never in a channel beside it — and the stream carries the generator's
//! PROFILE facts until its consumer drains or stops it.

use std::rc::Rc;

use relate_core::tokens::WorkspaceCharge;
use relate_core::Result;

use crate::metrics::ParkedRecord;
use crate::overlay::ExecGraph;
use crate::row::Row;

use super::batch_tail::BATCH_ROWS;
use super::feed::StreamedFeed;
use super::footprint::Footprint;
use super::profile_tick::{counted, ParkedFacts};
use super::scope::refresh_rows;

/// The batch-construction stride between `retained_rows_of` repricings: the
/// walk is O(batch), so it is amortized over this many rows instead of per
/// row or once per batch (the tail past the last stride is priced at the
/// end of the loop).
const PRICE_CHECK_ROWS: usize = 64;

/// One batch of rows off a [`RowStream`] (ADR-0660), never more than
/// [`BATCH_ROWS`] — the ADR-0555 batch bound.
pub(crate) struct RowBatch(Vec<Row>);

impl RowBatch {
    /// The wrapped rows, moved out — the container's one handoff to the
    /// consumer that needs the `Vec` itself, so no batch is re-collected
    /// into a fresh buffer.
    pub(crate) fn into_vec(self) -> Vec<Row> {
        self.0
    }
}

impl IntoIterator for RowBatch {
    type Item = Row;
    type IntoIter = std::vec::IntoIter<Row>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

/// The rows a stream pulls from: the container a clause arm already holds,
/// or a sequence produced one row at a time (a generator clause's spine, or
/// a breaker answering from its own state). Every form is the same stream
/// to the consumer (ADR-0660).
enum Source<'a> {
    Held(std::vec::IntoIter<Row>),
    /// A produced sequence, batched as it is pulled.
    Produced(Box<dyn Iterator<Item = Result<Row>> + 'a>),
    /// A produced sequence whose every pull does work that must finish even
    /// when the consumer stops early — the `CALL { … } IN TRANSACTIONS`
    /// arm, whose pulls run and commit one batch each.
    Completing(Box<dyn Iterator<Item = Result<Row>> + 'a>),
    /// A generator clause's own spine: a produced sequence whose early stop
    /// reaches its upstream stream and whose materializing form pays the
    /// generator's own ADR-0463 charge.
    Generator(StreamedFeed<'a>),
    /// Another stream transformed one bounded batch at a time — the
    /// `pass` disposition of a row-mapping clause ([`RowStream::map_batches`]).
    Mapped(MappedBatches<'a>),
}

/// One batch-at-a-time stream transform: pulls bounded batches from `input`,
/// hands each to `map`, charges the returned batch on the workspace ledger
/// for as long as the consumer holds it, and yields its rows one by one.
/// Drives both [`Source::Mapped`] ([`RowStream::map_batches`] /
/// [`RowStream::map_batches_adaptive`], which stop `input` on early exit) and
/// [`RowStream::write_barrier`] (wrapped in [`Source::Completing`] so writes
/// run to completion on early exit).
struct MappedBatches<'a> {
    input: Box<RowStream<'a>>,
    map: Box<dyn FnMut(Vec<Row>) -> Result<Vec<Row>> + 'a>,
    pending: std::vec::IntoIter<Row>,
    /// Input batch cap for the next upstream pull. Starts at `BATCH_ROWS` for
    /// unbounded consumers, or at `1` (doubling up to `BATCH_ROWS`) when a
    /// downstream `LIMIT` may stop early after a few passing rows.
    batch_size: usize,
    /// The batch the transform last handed back, charged for as long as the
    /// consumer holds it.
    retained: WorkspaceCharge,
}

impl<'a> MappedBatches<'a> {
    fn new(
        input: RowStream<'a>,
        map: impl FnMut(Vec<Row>) -> Result<Vec<Row>> + 'a,
        batch_size: usize,
    ) -> Self {
        Self {
            input: Box::new(input),
            map: Box::new(map),
            pending: Vec::new().into_iter(),
            batch_size,
            retained: WorkspaceCharge::empty(),
        }
    }

    /// The next transformed row: the pending batch's, or — once it is
    /// spent — the first row of the next non-empty transformed batch.
    fn pull(&mut self) -> Result<Option<Row>> {
        loop {
            if let Some(row) = self.pending.next() {
                return Ok(Some(row));
            }
            let Some(batch) = self.input.next_batch_up_to(self.batch_size)? else {
                return Ok(None);
            };
            if self.batch_size < BATCH_ROWS {
                self.batch_size = self.batch_size.saturating_mul(2).min(BATCH_ROWS);
            }
            let mapped = (self.map)(batch.into_vec())?;
            self.retained
                .resize_with(|| crate::workspace::retained_rows_of(&mapped))?;
            self.pending = mapped.into_iter();
        }
    }
}

impl Iterator for MappedBatches<'_> {
    type Item = Result<Row>;

    fn next(&mut self) -> Option<Self::Item> {
        self.pull().transpose()
    }
}

/// The inter-clause boundary's one input (ADR-0660): a pull stream of
/// bounded [`RowBatch`]es. The consumer never branches on the source — the
/// held container and a generator clause are the same stream to it — and a
/// fused generator's own PROFILE facts ride the stream until its consumer
/// drains or stops it. The lifetime is the producer's borrow scope; the
/// held source borrows nothing.
pub(crate) struct RowStream<'a> {
    rows: Source<'a>,
    stopped: bool,
    /// A fused generator's facts: reported when this stream is drained,
    /// stopped or errored, so the clause's PROFILE record states the rows
    /// it produced, never a projected population. Shared, so a consumer
    /// that kept a handle reports the same fact once.
    facts: Option<Rc<ParkedFacts<'a>>>,
    /// What pulling this stream still does to the graph: the footprint of
    /// every clause whose work runs as the consumer pulls — this stream's
    /// own clause and the lazy inputs it wraps (ADR-0859). Read through
    /// [`Self::pending`], which answers nothing for a settled stream.
    /// Boxed and absent until a clause names some: most streams carry
    /// none, and the footprint's name sets would triple the stream.
    pending: Option<Box<Pending<'a>>>,
}

/// A stream's pending work (ADR-0859): the footprint of the clauses its
/// pulls still run, and the graph view they run over — the view a drain
/// re-reads the drained rows' bound entities from when that work writes
/// entity state ([`Self::settle`]), so a row pulled in an early batch never
/// leaves a drain with a snapshot a later batch made stale.
pub(crate) struct Pending<'a> {
    footprint: Footprint,
    graph: &'a ExecGraph<'a>,
}

/// The re-read a stream's rows owe once its pending work is spent
/// (ADR-0859, [`RowStream::settle_due`]): re-read every bound entity when
/// that work wrote entity state, nothing otherwise.
#[derive(Clone, Copy)]
pub(crate) struct Settle<'a>(Option<&'a ExecGraph<'a>>);

impl Settle<'_> {
    /// Nothing owed: rows no pending write touched.
    pub(crate) const NONE: Settle<'static> = Settle(None);

    /// Whether the rows owe the re-read.
    pub(crate) fn is_due(self) -> bool {
        self.0.is_some()
    }

    /// Re-read the rows' bound entities when the re-read is owed.
    pub(crate) fn rows(self, rows: &mut [Row]) {
        if let Some(graph) = self.0 {
            refresh_rows(graph, rows);
        }
    }
}

impl<'a> Pending<'a> {
    /// The re-read this work owes its rows: due exactly when it writes
    /// entity state — the footprint's one answer, never a second field.
    fn settle(&self) -> Settle<'a> {
        Settle(self.footprint.writes_entities().then_some(self.graph))
    }

    /// Fold `other` in. One statement runs over one graph view, so the
    /// carried view stands for both.
    fn union(&mut self, other: &Pending<'a>) {
        self.footprint.union(&other.footprint);
    }
}

impl<'a> RowStream<'a> {
    /// The one construction form every constructor states its value
    /// through — the source, the facts, and any carried pending work together,
    /// so no construction path's result is patched after the fact.
    fn from_source_with_pending(
        rows: Source<'a>,
        facts: Option<Rc<ParkedFacts<'a>>>,
        pending: Option<Box<Pending<'a>>>,
    ) -> Self {
        Self {
            rows,
            stopped: false,
            facts,
            pending,
        }
    }

    fn from_source(rows: Source<'a>, facts: Option<Rc<ParkedFacts<'a>>>) -> Self {
        Self::from_source_with_pending(rows, facts, None)
    }

    /// Wrap this stream in a lazy layer that pulls from it as the consumer
    /// pulls: moves any live pending work onto the outer stream in one
    /// construction so no wrapping constructor can forget the handoff
    /// (ADR-0859).
    fn wrapping<'b>(
        mut self,
        build: impl FnOnce(Self) -> Source<'b>,
        facts: Option<Rc<ParkedFacts<'b>>>,
    ) -> RowStream<'b>
    where
        'a: 'b,
    {
        let inherited = self.take_pending();
        RowStream::from_source_with_pending(build(self), facts, inherited)
    }

    /// An empty held stream — zero rows, zero allocation.
    pub(crate) fn empty() -> Self {
        Self::held(Vec::new())
    }

    /// Wrap the rows a clause arm already holds — the held path.
    pub(crate) fn held(rows: Vec<Row>) -> Self {
        Self::from_source(Source::Held(rows.into_iter()), None)
    }

    /// Wrap held rows carrying the clause's PROFILE record — the held form
    /// that still reports: `probe()` and `is_held()` stay meaningful (the
    /// consumer's eager page and the projection's input charge read them),
    /// and the facts report at drain, stop or exhaustion like the produced
    /// forms'. The rows are in hand, so the count is known up front; the
    /// clause's own time is the arm's, not this stream's.
    pub(crate) fn held_profiled(rows: Vec<Row>, record: Option<ParkedRecord<'a>>) -> Self {
        let facts = ParkedFacts::new(record);
        if let Some(facts) = &facts {
            for row in &rows {
                facts.note_row(row);
            }
        }
        Self::from_source(Source::Held(rows.into_iter()), facts)
    }

    /// Wrap a sequence produced one row at a time — a breaker emitting
    /// from its own declared state, or a generator spine whose consumer
    /// never materializes it. The consumer batches it like the held source
    /// (ADR-0660).
    pub(crate) fn emitting(rows: impl Iterator<Item = Result<Row>> + 'a) -> Self {
        Self::from_source(Source::Produced(Box::new(rows)), None)
    }

    /// Wrap a sequence whose every pull does work that must finish even
    /// when the consumer stops early — the `CALL { … } IN TRANSACTIONS`
    /// arm, whose pulls run and commit one batch each, and the write
    /// barrier's transformed batches. A page's `LIMIT` stops the
    /// statement's rows, never the remaining batches: the materializing
    /// form ran every batch too, so [`Self::stop`] runs the rest and
    /// discards their rows.
    ///
    /// `record` is the clause's PROFILE position: with one attached, each
    /// pull is timed and each yielded row counted, so the clause reports
    /// the rows it actually produced once its consumer drains or stops the
    /// stream — never the empty probe of a produced source. The `IN
    /// TRANSACTIONS` arm's batch-facts cell rides inside its record
    /// (REL8-2047); every other completing form parks a plain record.
    #[cfg(test)]
    pub(crate) fn emitting_to_completion(
        rows: impl Iterator<Item = Result<Row>> + 'a,
        record: Option<ParkedRecord<'a>>,
    ) -> Self {
        Self::from_source(Source::Completing(Box::new(rows)), ParkedFacts::new(record))
    }

    /// Wrap a generator clause's spine as the stream — carrying its PROFILE
    /// position so the clause reports the rows it generated once the consumer
    /// is done, propagating early stops to its upstream stream, and routing
    /// materializing consumers through the generator's own charged drain.
    pub(crate) fn profiled(mut feed: StreamedFeed<'a>) -> Self {
        // The stats handle and pending work are read before the feed moves
        // into the source, so the stream is built in one construction.
        let facts = feed.facts();
        let inherited = feed.take_pending();
        Self::from_source_with_pending(Source::Generator(feed), facts, inherited)
    }

    /// Wrap this stream in a completing iterator whose side effects run to
    /// completion on [`Self::stop`], carrying its pending work onto the outer
    /// stream in one construction (ADR-0859). `record` is the clause's PROFILE
    /// position (`IN TRANSACTIONS` rides its batch-facts cell inside its
    /// record, REL8-2047).
    pub(crate) fn wrap_completing<'b, I>(
        self,
        build: impl FnOnce(Self) -> I,
        record: Option<ParkedRecord<'a>>,
    ) -> RowStream<'b>
    where
        I: Iterator<Item = Result<Row>> + 'b,
        'a: 'b,
    {
        self.wrapping(
            |input| Source::Completing(Box::new(build(input))),
            ParkedFacts::new(record),
        )
    }

    /// Transform this stream one bounded batch at a time (ADR-0660's
    /// `pass` disposition for a clause that maps or filters each row
    /// independently): `map` takes the batch just pulled and answers the
    /// rows to emit, so the clause's output is never held beside its input
    /// — one batch is in flight. Unlike the write barrier, a consumer's
    /// early exit stops the input too: nothing past the page is pulled.
    /// `record` is the clause's PROFILE position; the emitted rows are
    /// counted as they are pulled.
    pub(crate) fn map_batches<'b>(
        self,
        map: impl FnMut(Vec<Row>) -> Result<Vec<Row>> + 'b,
        record: Option<ParkedRecord<'a>>,
    ) -> RowStream<'b>
    where
        'a: 'b,
    {
        self.map_batches_mode(map, record, BATCH_ROWS)
    }

    /// Adaptive variant of [`Self::map_batches`] for row-mapping filters
    /// followed by a `LIMIT`: starts pulling 1 row at a time and doubles up to
    /// `BATCH_ROWS`, so a small `LIMIT` stops immediately once enough passing
    /// rows are found without evaluating the filter on a full 1024-row batch.
    pub(crate) fn map_batches_adaptive<'b>(
        self,
        map: impl FnMut(Vec<Row>) -> Result<Vec<Row>> + 'b,
        record: Option<ParkedRecord<'a>>,
    ) -> RowStream<'b>
    where
        'a: 'b,
    {
        self.map_batches_mode(map, record, 1)
    }

    fn map_batches_mode<'b>(
        self,
        map: impl FnMut(Vec<Row>) -> Result<Vec<Row>> + 'b,
        record: Option<ParkedRecord<'a>>,
        batch_size: usize,
    ) -> RowStream<'b>
    where
        'a: 'b,
    {
        self.wrapping(
            |input| Source::Mapped(MappedBatches::new(input, map, batch_size)),
            ParkedFacts::new(record),
        )
    }

    /// The next batch, `None` once the stream is spent. An error ends the
    /// stream; a stopped stream yields nothing further. Exhaustion and an
    /// error both report a fused generator's facts.
    pub(crate) fn next_batch(&mut self) -> Result<Option<RowBatch>> {
        self.next_batch_up_to(BATCH_ROWS)
    }

    /// Pull up to `max_rows` (at least 1, capped at `BATCH_ROWS`) into the
    /// next batch.
    pub(crate) fn next_batch_up_to(&mut self, max_rows: usize) -> Result<Option<RowBatch>> {
        let cap = max_rows.clamp(1, BATCH_ROWS);
        let mut batch: Vec<Row> = Vec::new();
        // The batch under construction is on the workspace ledger while it
        // fills — the same per-batch rule the drain and the write barrier
        // follow — so a pool too small for one batch's rows refuses as the
        // rows land, never after a whole unbilled container is in hand.
        // The reservation covers the construction window alone: it is
        // released here, and the caller bills the rows it takes — the
        // drain's retained total, the barrier's input charge. The landing
        // funnels and the aggregation fold instead charge the state they
        // build (the landed rows, the group table), relying on a
        // one-batch allowance: at most one batch of input rows rides
        // unpriced beside that state.
        let mut charge = WorkspaceCharge::empty();
        while batch.len() < cap {
            match self.next_row()? {
                Some(row) => {
                    batch.push(row);
                    if batch.len().is_multiple_of(PRICE_CHECK_ROWS) {
                        charge.resize_with(|| crate::workspace::retained_rows_of(&batch))?;
                    }
                }
                None => break,
            }
        }
        if !batch.is_empty() {
            // The tail past the last chunk boundary is priced too, so the
            // construction window is covered end to end.
            charge.resize_with(|| crate::workspace::retained_rows_of(&batch))?;
        }
        drop(charge);
        if batch.is_empty() {
            Ok(None)
        } else {
            Ok(Some(RowBatch(batch)))
        }
    }

    /// The next single row, `None` once the stream is spent — the pull the
    /// `IN TRANSACTIONS` arm takes, whose batch size is its own batch
    /// boundary, not the stream's [`BATCH_ROWS`]. An error ends the stream
    /// at the pull that produced it (ADR-0660's error ordering); exhaustion
    /// and an error both report a fused generator's facts.
    pub(crate) fn next_row(&mut self) -> Result<Option<Row>> {
        if self.stopped {
            return Ok(None);
        }
        let facts = self.facts.as_deref();
        let next = match &mut self.rows {
            Source::Held(rows) => Ok(rows.next()),
            Source::Produced(rows) | Source::Completing(rows) => {
                counted(facts, || rows.next().transpose())
            }
            Source::Generator(feed) => counted(facts, || feed.generate()),
            Source::Mapped(mapped) => counted(facts, || mapped.pull()),
        };
        match next {
            Ok(Some(row)) => Ok(Some(row)),
            Err(error) => {
                self.stopped = true;
                self.report_facts();
                Err(error)
            }
            Ok(None) => {
                self.report_facts();
                Ok(None)
            }
        }
    }

    /// The consumer's early exit: the producer generates nothing further,
    /// and the rows it did produce are its reported fact. A completing
    /// source ([`Self::wrap_completing`]) runs out its remaining
    /// work first — the consumer stops the rows, not the transactions —
    /// and the rows past the page are discarded; a batch's error still
    /// surfaces.
    pub(crate) fn stop(&mut self) -> Result<()> {
        if self.stopped {
            return Ok(());
        }
        // One exhaustive match owns the stop policy of every source: a
        // mapped stream's input, and a feed's upstream, are stopped with it
        // (so a generator below generates nothing further and reports its
        // facts); a completing source runs out its remaining work.
        match &mut self.rows {
            Source::Completing(_) => {
                while self.next_batch()?.is_some() {}
                self.stopped = true;
            }
            Source::Mapped(mapped) => {
                mapped.input.stop()?;
                self.halt();
            }
            Source::Generator(feed) => {
                feed.stop_inputs()?;
                self.halt();
            }
            Source::Held(_) | Source::Produced(_) => self.halt(),
        }
        Ok(())
    }

    fn halt(&mut self) {
        self.stopped = true;
        self.report_facts();
    }

    /// The rows already in hand, for the shape and warm-up decisions that
    /// read a row before the walk starts; empty for a produced source.
    pub(crate) fn probe(&self) -> &[Row] {
        match &self.rows {
            Source::Held(rows) => rows.as_slice(),
            Source::Produced(_)
            | Source::Completing(_)
            | Source::Generator(_)
            | Source::Mapped(_) => &[],
        }
    }

    /// Whether the stream is the empty held container — the shape a folded
    /// `MATCH` leaves beside its aggregation. A produced source is never
    /// this: its rows are not in hand. Derived from the two accessors, so
    /// the `Source` discriminator keeps one matcher.
    pub(crate) fn is_empty_held(&self) -> bool {
        self.is_held() && self.probe().is_empty()
    }

    /// Whether the rows are a container already in hand rather than
    /// produced as the consumer pulls them. The projection's eager page
    /// reads it: a held input pages before evaluating the clause's items,
    /// a produced one pages inside its streaming fold.
    pub(crate) fn is_held(&self) -> bool {
        matches!(self.rows, Source::Held(_))
    }

    /// What pulling the stream still does to the graph (ADR-0859): the
    /// footprint of every clause whose work runs as the consumer pulls —
    /// a write barrier's writes and the reads its batches evaluate, a
    /// mapping `WITH`'s or a generator's per-row reads, an `IN
    /// TRANSACTIONS` body's — carried through every layer that wraps a
    /// lazy input ([`Self::map_batches`], [`Self::write_barrier`]).
    /// `None` for a settled stream: a held container's clauses ran when it
    /// was filled, and a stopped stream ran out its remaining work at the
    /// stop. The eager clause boundary reads it — a clause whose footprint
    /// conflicts with it drains the stream first, so every clause sees
    /// the graph serial clause order fixes.
    pub(crate) fn pending(&self) -> Option<&Footprint> {
        self.live_pending().map(|pending| &pending.footprint)
    }

    /// The re-read the stream's rows owe once its pending work is spent
    /// (ADR-0859) — due exactly when pulling it still writes entity state.
    /// [`Self::drain`] and [`Self::materialize`] settle themselves; a
    /// consumer that pulls batch by batch and holds the rows (a
    /// projection's landing, an aggregation) takes this before the pulls
    /// and settles its rows after the stream is spent.
    pub(crate) fn settle_due(&self) -> Settle<'a> {
        self.live_pending().map_or(Settle::NONE, Pending::settle)
    }

    /// The pending work, `None` for a settled stream — the one home of the
    /// rule that a held or stopped stream's pending facts are void. A
    /// stream that is spent but neither held nor stopped still answers
    /// it, so the drain that spent it can settle its rows.
    fn live_pending(&self) -> Option<&Pending<'a>> {
        self.pending.as_deref().filter(|_| self.is_unsettled())
    }

    /// Whether the stream's pending facts still apply: neither held nor
    /// stopped (a produced stream already spent still answers yes, for
    /// the drain that spent it).
    fn is_unsettled(&self) -> bool {
        !self.stopped && !self.is_held()
    }

    /// Record that pulling this stream runs the work of a clause with
    /// `footprint` over `graph` — the dispatcher's note on the stream a
    /// clause arm produced. A settled stream runs nothing more, so the
    /// footprint is never folded for it.
    pub(crate) fn note_pending<'f>(
        &mut self,
        footprint: impl FnOnce() -> &'f Footprint,
        graph: &'a ExecGraph<'a>,
    ) {
        if !self.is_unsettled() {
            return;
        }
        let footprint = footprint();
        if footprint.is_empty() {
            return;
        }
        self.add_pending(Box::new(Pending {
            footprint: footprint.clone(),
            graph,
        }));
    }

    fn add_pending(&mut self, pending: Box<Pending<'a>>) {
        match &mut self.pending {
            Some(carried) => carried.union(&pending),
            None => self.pending = Some(pending),
        }
    }

    /// Move this stream's pending footprint out for a wrapping layer; a
    /// settled stream hands over none.
    pub(super) fn take_pending(&mut self) -> Option<Box<Pending<'a>>> {
        let live = self.live_pending().is_some();
        self.pending.take().filter(|_| live)
    }

    /// The fused generator's facts, for the consumer that reads the time
    /// it excludes from its own record after the walk. The stream may
    /// already have reported them; the handle keeps the time reachable.
    pub(super) fn facts(&self) -> Option<Rc<ParkedFacts<'a>>> {
        self.facts.clone()
    }

    fn report_facts(&self) {
        if let Some(facts) = &self.facts {
            facts.report();
        }
    }

    /// Take the rows of a held stream, refusing a produced one: the
    /// sink-projected feed's container is the sink's own rows, never a
    /// generator's.
    pub(crate) fn into_held(self) -> Result<Vec<Row>> {
        let stopped = self.stopped;
        match self.rows {
            Source::Held(rows) => Ok(held_or_stopped(rows, stopped)),
            Source::Produced(_)
            | Source::Completing(_)
            | Source::Generator(_)
            | Source::Mapped(_) => Err(relate_core::Error::internal(
                "a sink-projected feed arrived as a generated feed",
            )),
        }
    }

    /// Drain the stream into the held vector a collecting consumer takes.
    /// A generator spine materializes through its own charged form, so the
    /// retained container is billed exactly as the generator's clause
    /// bills it; a produced sequence collects through the same charged
    /// batch loop as [`Self::drain`] (its PROFILE facts report at
    /// exhaustion, as the streaming walk's do), never a bare `collect`.
    pub(crate) fn materialize(mut self) -> Result<Vec<Row>> {
        // The stopped-stream rule owns every source here, the generator's
        // materializing form included: a stopped stream hands over nothing
        // whatever entry point the consumer calls (`held_or_stopped`'s
        // contract, stated for the whole stream rather than the held arm).
        if self.stopped {
            return Ok(Vec::new());
        }
        if let Source::Generator(feed) = &mut self.rows {
            let mut rows = feed.materialize()?;
            self.settle_due().rows(&mut rows);
            return Ok(rows);
        }
        self.drain()
    }

    /// Drain the stream into the held vector a not-yet-migrated clause arm
    /// still takes — the one handoff of the incremental migration
    /// (ADR-0660); it disappears as the arms become transformers. The
    /// vector is one retaining container, so every batch is billed as it
    /// lands (ADR-0463): a generated source drained here refuses under the
    /// workspace cap the way [`Self::materialize`] does, never after the
    /// whole expansion is already in hand.
    pub(crate) fn drain(&mut self) -> Result<Vec<Row>> {
        // A held container is handed over, not rebuilt: its buffer moves
        // out whole (the rows are already charged by whoever held them),
        // so a clause boundary costs no copy.
        if let Source::Held(rows) = &mut self.rows {
            let rows = std::mem::take(rows);
            self.report_facts();
            return Ok(held_or_stopped(rows, self.stopped));
        }
        let mut rows = Vec::new();
        let mut retained = WorkspaceCharge::empty();
        while let Some(batch) = self.next_batch()? {
            rows.extend(batch);
            retained.resize_with(|| crate::workspace::retained_rows_of(&rows))?;
        }
        // Every pending batch has run: a row pulled before a later batch
        // wrote its bound entity re-reads it (ADR-0859).
        self.settle_due().rows(&mut rows);
        Ok(rows)
    }

    /// The write clauses' barrier (ADR-0660's `pass` disposition): `SET`,
    /// `REMOVE`, `DELETE`, `MERGE`, `CREATE` and `FOREACH` pull the input
    /// one bounded batch at a time and hand each batch to `write` before
    /// pulling the next, and the write's transformed rows are emitted as
    /// this stream's own rows — one batch in flight, never the statement's
    /// whole output. A consumer that stops early (a page, a `LIMIT`) stops
    /// the rows, never the writes: the completing stream runs every
    /// remaining batch on `stop`, the `CALL { … } IN TRANSACTIONS`
    /// contract. `record` is the clause's PROFILE position: the emitted
    /// rows are counted as they are pulled, so the clause reports the rows
    /// its batches produced.
    pub(crate) fn write_barrier<'b>(
        self,
        mut write: impl FnMut(Vec<Row>) -> Result<Vec<Row>> + 'b,
        record: Option<ParkedRecord<'a>>,
    ) -> RowStream<'b>
    where
        'a: 'b,
    {
        self.wrap_completing(
            move |input| {
                MappedBatches::new(
                    input,
                    move |input_rows| {
                        // The batch is on the ledger while the write holds it.
                        let input_charge = WorkspaceCharge::retain_with(|| {
                            crate::workspace::retained_rows_of(&input_rows)
                        })?;
                        let written = write(input_rows);
                        drop(input_charge);
                        written
                    },
                    BATCH_ROWS,
                )
            },
            record,
        )
    }
}

/// The held handoff's one rule: a stopped stream hands over nothing — the
/// consumer stopped the rows, so `drain`, `materialize` and `into_held`
/// answer alike whatever entry point a consumer happens to call.
fn held_or_stopped(rows: std::vec::IntoIter<Row>, stopped: bool) -> Vec<Row> {
    if stopped {
        Vec::new()
    } else {
        rows.collect()
    }
}

#[cfg(test)]
#[path = "stream_tests.rs"]
mod tests;
