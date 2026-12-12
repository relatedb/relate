//! The streamed-generator feed spine (ADR-0555): the one copy of the
//! protocol every generator clause (`UNWIND`, `LOAD CSV`) shares — the
//! input iteration, the PROFILE stats, the ADR-0463 materializing charge — over a per-producer [`FeedSource`]
//! that owns exactly its own facts: how a source opens and how a row is
//! pulled.
//!
//! The inter-clause boundary's own type lives here too (ADR-0660):
//! [`RowStream`], the one input every clause arm receives, pulling bounded
//! [`RowBatch`]es. A generator spine is a source of that same stream — the
//! dispatcher parks a fused generator in the stream slot itself, never in
//! a channel beside it — and the stream carries the generator's PROFILE
//! facts until its consumer drains or stops it.

use std::rc::Rc;

use relate_core::tokens::WorkspaceCharge;
use relate_core::Result;

use crate::ctx::ExecCtx;

use crate::metrics::ParkedRecord;
use crate::row::Row;

use super::batch_tail::BATCH_ROWS;
use super::footprint::Footprint;
use super::profile_tick::{counted, timed, ParkedFacts};
use super::scope::refresh_rows;
use crate::overlay::ExecGraph;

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
    /// A generator clause's own spine: a produced sequence that also
    /// carries the materializing charge its collecting consumer pays.
    Generator(StreamedFeed<'a>),
    /// A generator spine no consumer materializes — the expanding form. It
    /// is its own variant, not a boxed iterator, so a consumer's early stop
    /// reaches the upstream stream the spine pulls its outer rows from.
    Expanding(StreamedFeed<'a>),
    /// Another stream transformed one bounded batch at a time — the
    /// `pass` disposition of a row-mapping clause ([`RowStream::map_batches`]).
    Mapped(MappedBatches<'a>),
}

/// The state of a [`Source::Mapped`] stream: the input it pulls from, the
/// per-batch transform, the one batch in flight, and the PROFILE facts of
/// the rows it yields.
struct MappedBatches<'a> {
    input: Box<RowStream<'a>>,
    map: Box<dyn FnMut(Vec<Row>) -> Result<Vec<Row>> + 'a>,
    pending: std::vec::IntoIter<Row>,
    /// Input batch cap for the next upstream pull. Starts at `BATCH_ROWS` for
    /// unbounded consumers, or at `1` (doubling up to `BATCH_ROWS`) when a
    /// downstream `LIMIT` may stop early after a few passing rows.
    batch_size: usize,
    adaptive: bool,
    /// The batch the transform last handed back, charged for as long as the
    /// consumer holds it.
    retained: WorkspaceCharge,
}

impl MappedBatches<'_> {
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
            if self.adaptive && self.batch_size < BATCH_ROWS {
                self.batch_size = self.batch_size.saturating_mul(2).min(BATCH_ROWS);
            }
            let mapped = (self.map)(batch.into_vec())?;
            self.retained
                .resize_with(|| crate::workspace::retained_rows_of(&mapped))?;
            self.pending = mapped.into_iter();
        }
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
    /// through — the source and the facts together, so no construction
    /// path's result is patched after the fact.
    fn from_source(rows: Source<'a>, facts: Option<Rc<ParkedFacts<'a>>>) -> Self {
        Self {
            rows,
            stopped: false,
            facts,
            pending: None,
        }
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
    pub(crate) fn emitting_to_completion(
        rows: impl Iterator<Item = Result<Row>> + 'a,
        record: Option<ParkedRecord<'a>>,
    ) -> Self {
        Self::from_source(Source::Completing(Box::new(rows)), ParkedFacts::new(record))
    }

    /// Wrap a generator clause's spine as the stream — the parked form,
    /// whose projection consumer may materialize it under the generator's
    /// own charge — carrying its PROFILE position so the clause reports the
    /// rows it generated once the consumer is done.
    pub(crate) fn profiled(feed: StreamedFeed<'a>) -> Self {
        // The stats handle is derived from the feed that owns it, never
        // carried beside it — read before the feed moves into the source.
        let facts = feed.facts();
        let mut feed = feed;
        // A feed over a live upstream carries that upstream's pending work
        // (ADR-0859): the stream inherits it, so the next clause's boundary
        // reads what pulling this stream still runs.
        let inherited = feed.take_pending();
        Self::from_source(Source::Generator(feed), facts).inheriting(inherited)
    }

    /// Wrap a generated sequence that no consumer materializes — the
    /// expanding form, drained or stopped by the clause that follows —
    /// carrying the generator's PROFILE facts.
    pub(crate) fn expanding(feed: StreamedFeed<'a>) -> Self {
        // The stats handle is read before the feed moves into the source,
        // as `profiled` does — the expanding twin states its whole value
        // in one construction, the unprofiled `emitting` never patched.
        let facts = feed.facts();
        let mut feed = feed;
        let inherited = feed.take_pending();
        Self::from_source(Source::Expanding(feed), facts).inheriting(inherited)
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
        self.map_batches_mode(map, record, BATCH_ROWS, false)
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
        self.map_batches_mode(map, record, 1, true)
    }

    fn map_batches_mode<'b>(
        mut self,
        map: impl FnMut(Vec<Row>) -> Result<Vec<Row>> + 'b,
        record: Option<ParkedRecord<'a>>,
        batch_size: usize,
        adaptive: bool,
    ) -> RowStream<'b>
    where
        'a: 'b,
    {
        // The mapping pulls its input as the consumer pulls it, so the
        // input's pending work stays pending through this layer.
        let inherited = self.take_pending();
        RowStream::from_source(
            Source::Mapped(MappedBatches {
                input: Box::new(self),
                map: Box::new(map),
                pending: Vec::new().into_iter(),
                batch_size,
                adaptive,
                retained: WorkspaceCharge::empty(),
            }),
            ParkedFacts::new(record),
        )
        .inheriting(inherited)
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
            Source::Generator(feed) | Source::Expanding(feed) => counted(facts, || feed.generate()),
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
    /// source ([`Self::emitting_to_completion`]) runs out its remaining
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
        // facts); a completing source runs out its remaining work below.
        let completes = match &mut self.rows {
            Source::Mapped(mapped) => {
                mapped.input.stop()?;
                false
            }
            Source::Generator(feed) | Source::Expanding(feed) => {
                feed.stop_inputs()?;
                false
            }
            Source::Completing(_) => true,
            Source::Held(_) | Source::Produced(_) => false,
        };
        if !completes {
            self.stopped = true;
            self.report_facts();
            return Ok(());
        }
        while self.next_batch()?.is_some() {}
        self.stopped = true;
        Ok(())
    }

    /// The rows already in hand, for the shape and warm-up decisions that
    /// read a row before the walk starts; empty for a produced source.
    pub(crate) fn probe(&self) -> &[Row] {
        match &self.rows {
            Source::Held(rows) => rows.as_slice(),
            Source::Produced(_)
            | Source::Completing(_)
            | Source::Generator(_)
            | Source::Expanding(_)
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

    /// Move this stream's pending footprint out — the wrapping layer's
    /// half of the handoff ([`Self::inheriting`]); a settled stream hands
    /// over none.
    pub(crate) fn take_pending(&mut self) -> Option<Box<Pending<'a>>> {
        let live = self.live_pending().is_some();
        self.pending.take().filter(|_| live)
    }

    /// This stream carrying the pending work of the lazy input it wraps —
    /// the construction-time half of [`Self::pending`], for the layers
    /// that pull an input as they are pulled.
    pub(crate) fn inheriting(mut self, pending: Option<Box<Pending<'a>>>) -> Self {
        if let Some(pending) = pending {
            self.add_pending(pending);
        }
        self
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
            | Source::Expanding(_)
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
    pub(crate) fn materialize(self) -> Result<Vec<Row>> {
        // The stopped-stream rule owns every source here, the generator's
        // materializing form included: a stopped stream hands over nothing
        // whatever entry point the consumer calls (`held_or_stopped`'s
        // contract, stated for the whole stream rather than the held arm).
        if self.stopped {
            return Ok(Vec::new());
        }
        let settle = self.settle_due();
        let Self {
            rows,
            stopped: _,
            facts,
            pending,
        } = self;
        match rows {
            Source::Generator(feed) => {
                let mut rows = feed.materialize()?;
                settle.rows(&mut rows);
                Ok(rows)
            }
            Source::Held(rows) => {
                if let Some(facts) = &facts {
                    facts.report();
                }
                Ok(rows.collect())
            }
            produced => RowStream::from_source(produced, facts)
                .inheriting(pending)
                .drain(),
        }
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
    ) -> Result<RowStream<'b>>
    where
        'a: 'b,
    {
        // The barrier pulls its input batch by batch, so the input's
        // pending work stays pending through the barrier.
        let mut stream = self;
        let inherited = stream.take_pending();
        let mut pending: std::vec::IntoIter<Row> = Vec::new().into_iter();
        // The one batch in flight as this stream's state: the rows the last
        // write handed back, charged for as long as the consumer holds them.
        let mut retained = WorkspaceCharge::empty();
        let rows = std::iter::from_fn(move || loop {
            if let Some(row) = pending.next() {
                return Some(Ok(row));
            }
            let batch = match stream.next_batch() {
                Ok(Some(batch)) => batch,
                Ok(None) => return None,
                Err(error) => return Some(Err(error)),
            };
            let input_rows = batch.into_vec();
            // The batch is on the ledger while the write holds it.
            let input_charge = match WorkspaceCharge::retain_with(|| {
                crate::workspace::retained_rows_of(&input_rows)
            }) {
                Ok(charge) => charge,
                Err(error) => return Some(Err(error)),
            };
            let written = write(input_rows);
            drop(input_charge);
            let written = match written {
                Ok(written) => written,
                Err(error) => return Some(Err(error)),
            };
            if let Err(error) =
                retained.resize_with(|| crate::workspace::retained_rows_of(&written))
            {
                return Some(Err(error));
            }
            pending = written.into_iter();
        });
        Ok(RowStream::<'b>::emitting_to_completion(rows, record).inheriting(inherited))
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

/// One streamed producer's source protocol. The spine
/// ([`StreamedFeed`]) drives it: opens each input row's source, pulls its
/// rows one at a time, and bills the materializing form.
pub(crate) trait FeedSource {
    /// Open `row`'s source. `Ok(false)`: this row contributes nothing (a
    /// null URL, an empty expansion) — the spine moves to the next input
    /// row; the inputs' exhaustion is the spine's own fact, read from its
    /// iterator. An implementation that loops while skipping (the null
    /// URL, the blank record) samples `cancel_tick` once per iteration,
    /// so a source of only skippable rows stays cancellable.
    fn open(&mut self, ctx: ExecCtx<'_>, row: Row) -> Result<bool>;

    /// The charge facts of the open source — the rows it will add and the
    /// carried width — read by the materializing form alone, before its
    /// first row is built. A source whose count costs a walk (the LOAD
    /// CSV record count re-walks the remaining text) pays it here only:
    /// the streamed path never counts what it will not bill.
    fn charge_facts(&self) -> Result<(usize, usize)>;

    /// The next row of the open source, `Ok(None)` once it is spent, an
    /// error when the source fails (the producer's natural answer: next
    /// row, done, or error). The implementation samples `cancel_tick` once
    /// per loop iteration — including the iterations that skip a non-row (a
    /// blank record, a spent element). The PROFILE timing and row note are
    /// the stream's: [`RowStream::next_row`]'s `counted` wrap on the
    /// streamed path, `held_rows` on the materializing drain.
    fn pull(&mut self, ctx: ExecCtx<'_>) -> Result<Option<Row>>;
}

/// The rows of a generator clause, produced one at a time and never
/// retained: the spine over a [`FeedSource`]. A consumer that folds rows
/// as they arrive (an aggregation) holds constant state however long the
/// source is, and a consumer that stops early never generates the rest.
pub(crate) struct StreamedFeed<'a> {
    ctx: ExecCtx<'a>,
    /// The outer rows, a stream: a held vector (`new`) or the upstream
    /// itself (`over_stream`). Boxed: a stream may itself be a feed.
    inputs: Box<RowStream<'a>>,
    source: Box<dyn FeedSource + 'a>,
    /// Shared with the dispatcher so the PROFILE record of this clause can
    /// report after a consumer drained the feed. `None` when unprofiled.
    facts: Option<Rc<ParkedFacts<'a>>>,
}

impl<'a> StreamedFeed<'a> {
    /// The feed owns its PROFILE facts — built here from the clause's
    /// record, never carried beside the feed by every producer that parks
    /// one.
    pub(crate) fn new(
        ctx: ExecCtx<'a>,
        rows: Vec<Row>,
        source: Box<dyn FeedSource + 'a>,
        record: Option<ParkedRecord<'a>>,
    ) -> Self {
        Self::with_inputs(ctx, RowStream::held(rows), source, record)
    }

    /// A feed over an upstream stream: the outer rows are pulled one at a
    /// time as the consumer pulls, never drained into a vector first, so a
    /// long upstream expansion is never held.
    /// Only a source whose opening cannot write what the upstream reads
    /// may take this form — the caller owns that admission (the `CALL`
    /// product's park admission is the precedent), and the eager clause
    /// boundary has already drained any upstream work that conflicts with
    /// the clause (ADR-0859).
    pub(crate) fn over_stream(
        ctx: ExecCtx<'a>,
        upstream: RowStream<'a>,
        source: Box<dyn FeedSource + 'a>,
        record: Option<ParkedRecord<'a>>,
    ) -> Self {
        Self::with_inputs(ctx, upstream, source, record)
    }

    fn with_inputs(
        ctx: ExecCtx<'a>,
        inputs: RowStream<'a>,
        source: Box<dyn FeedSource + 'a>,
        record: Option<ParkedRecord<'a>>,
    ) -> Self {
        Self {
            ctx,
            inputs: Box::new(inputs),
            source,
            facts: ParkedFacts::new(record),
        }
    }

    /// Move the upstream's pending work out (ADR-0859): the product's
    /// stream inherits it, so a later clause's boundary sees what pulling
    /// the product still runs. `None` for a held input.
    pub(crate) fn take_pending(&mut self) -> Option<Box<Pending<'a>>> {
        self.inputs.take_pending()
    }

    /// The consumer's early exit reaches the upstream: its generator
    /// generates nothing further and reports its facts.
    fn stop_inputs(&mut self) -> Result<()> {
        self.inputs.stop()
    }

    /// The feed's own PROFILE facts, shared with [`RowStream::profiled`]
    /// before a consumer takes the feed.
    pub(super) fn facts(&self) -> Option<Rc<ParkedFacts<'a>>> {
        self.facts.clone()
    }

    /// The next generated row: the open source's next row, or — once it is
    /// spent — the next input row's source. `Ok(None)` once the inputs are
    /// exhausted. The opener's charge facts are never read here: a
    /// generated row is never retained, so they serve the materializing
    /// form alone.
    fn generate(&mut self) -> Result<Option<Row>> {
        loop {
            if let Some(row) = self.source.pull(self.ctx)? {
                return Ok(Some(row));
            }
            let Some(row) = self.inputs.next_row()? else {
                return Ok(None);
            };
            // An `Ok(false)` row contributes nothing: the next pull on the
            // spent source answers `None` and the loop moves on.
            self.source.open(self.ctx, row)?;
        }
    }

    /// Drain the feed into a held vector, charging each source's output to
    /// the running total before its first row is built: the clause's
    /// materializing form, for a consumer that cannot fold as rows arrive
    /// (ADR-0463 — the output vector is one retaining container; its
    /// running total is the guard's). The drain books the same PROFILE
    /// facts the streaming walk does — each row noted, the whole drain
    /// under the clause's clock — so a parked feed that resolves to a
    /// collecting consumer reports the rows it generated, whichever
    /// consumer drained it.
    pub(crate) fn materialize(self) -> Result<Vec<Row>> {
        let Self {
            ctx,
            mut inputs,
            source,
            facts,
        } = self;
        timed(facts.as_deref(), || {
            let rows = std::iter::from_fn(|| inputs.next_row().transpose());
            held_rows(ctx, rows, source, facts.as_deref())
        })
    }
}

/// The materializing drain: open each input row's source, charge its output
/// before its first row is built, pull the rows. `facts` is the PROFILE
/// facts of a feed whose rows are being collected; a source drained alone
/// (the `CALL` composition's materializing form, which has no streamed
/// clause to report) passes none, so nothing is fabricated for the rows a
/// consumer holds.
pub(super) fn held_rows(
    ctx: ExecCtx<'_>,
    inputs: impl IntoIterator<Item = Result<Row>>,
    mut source: Box<dyn FeedSource + '_>,
    facts: Option<&ParkedFacts<'_>>,
) -> Result<Vec<Row>> {
    let mut retained = ctx.graph.retain_bytes(0)?;
    let mut rows = Vec::new();
    for row in inputs {
        let row = row?;
        // A row that contributes nothing is skipped, never billed.
        if !source.open(ctx, row)? {
            continue;
        }
        let (count, width) = source.charge_facts()?;
        retained.add_rows(ctx.graph, count, width)?;
        while let Some(row) = source.pull(ctx)? {
            if let Some(facts) = facts {
                facts.note_row(&row);
            }
            rows.push(row);
        }
    }
    Ok(rows)
}

impl Iterator for StreamedFeed<'_> {
    type Item = Result<Row>;

    fn next(&mut self) -> Option<Self::Item> {
        self.generate().transpose()
    }
}

#[cfg(test)]
#[path = "feed_tests.rs"]
mod tests;
