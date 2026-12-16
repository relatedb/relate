//! Streaming clause stages (ADR-0555, LABS-1439).
//!
//! The clause driver hands the rows of one clause to the next as a whole
//! vector. For `MATCH (a), (b) … MATCH …` that vector is the cross product
//! of the first clause, retained and charged against the per-value
//! expression cap although the second clause consumes it row by row. The
//! general rule this module states: **a clause that maps each input row to
//! zero or more output rows is a stage, not a barrier**. A run of stages
//! after a `MATCH` is one push pipeline: the head clause's walk offers each
//! finished row to the first stage ([`RowFold`], the contract the
//! aggregation fold already uses), a stage buffers at most [`CHAIN_BATCH`]
//! rows and runs its transform over them, and what the transform emits goes
//! to the next stage the same way — a `MATCH` stage by handing the next
//! stage to its operator ladder as the fold, so its own walk pushes row by
//! row and never builds the batch's output.
//!
//! **Stages** (stream; hold at most a batch per stage):
//! - a plain or `OPTIONAL` `MATCH` (default match mode, not `SEARCH`);
//! - a projection-only `WITH`: no aggregation, `DISTINCT`, `ORDER BY`,
//!   `SKIP` or `LIMIT` (the `WHERE` filter is per-row and streams).
//!
//! **Barriers** (the pipeline ends before them; the held path takes the
//! rows): the breakers — aggregation, `DISTINCT`, `ORDER BY`, `SKIP`,
//! `LIMIT` — and every clause kind not listed as a stage (`SEARCH`,
//! `UNWIND`, `CALL`, subqueries, writes). An aggregating
//! `WITH`/`RETURN` right after the run is the one barrier the pipeline
//! feeds directly: the run's last stage folds into it as rows are emitted
//! (the #110 mechanism), so the breaker holds its own group state and
//! nothing else. Any other barrier receives the last stage's output as a
//! vector; that vector is charged per row into one retaining container
//! (ADR-0463), exactly as the clause's own output vector was, so memory
//! scales with what the last stage emits, never with what an earlier stage
//! produced. A `FINISH` after the run (or right after the head) keeps
//! nothing: the rows land in the count-only sink, still produced so their
//! errors raise.
//!
//! Semantics are the held path's. Row order: batches are consecutive
//! slices of the upstream output and every stage emits per input row in
//! input order, so the sequence is unchanged. Relationship uniqueness is
//! per clause (a fresh per-clause used-set either way). The stages read
//! only, so side-effect order is untouched. A deadline or cancellation is
//! observed by the operator ladder's per-row ticks and the per-batch check
//! here. An error surfaces for the same statement but, as ADR-0555 notes,
//! may now surface before an upstream clause has finished.
//!
//! The pipeline stays off a stage the held path serves better or carries
//! behaviour a per-batch run would lose: a `MATCH` an aggregate fold
//! answers in one pass over the whole entering row set, a `MATCH` with a
//! limit cap (its early exit lives in the walker), and a lone trailing
//! `WITH` that would only hand a collector the rows the sink projection
//! already builds. PROFILE runs the pipeline too: a held path under
//! PROFILE would materialize the clause's whole output, changing the
//! memory shape of the very statement PROFILE reports. Each consumed
//! stage records its own facts instead — the sidecar in
//! `profile_chain.rs` ([`StageStats`]).

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashSet;

use relate_core::Result;
use relate_ir::{Clause, Expr, MatchMode, PathPattern};
use relate_planner::MatchStrategy;

use crate::ctx::ExecCtx;
use crate::metrics::ParkedRecord;
use crate::overlay::{ExecGraph, RetainedTotal};
use crate::row::Row;

use super::match_arm::hash_join_disabled;

use super::aggregate::Aggregation;
use super::classification::{ProjectionClass, ProjectionFields};
use super::closed_conjuncts::judge_entering_filter;
use super::ladder_facts::MatchClauseInputs;
use super::match_clause::{charge_and_fold, run_match_operator_ladder, LadderRun};
use super::match_consumer::{open_sink, Sink};
use super::match_folds::fold_would_take;
use super::match_stage_cache::MatchStageCache;
use super::pattern_policies::{MatchFold, RowFold};
use super::profile_chain::{CountingFold, StageStats};
use super::project::{
    maps_each_row, open_match_fold, project_scoped_batch, streams_into_projection, RowSource,
};
use super::pushdown::{live_from, match_limit_cap, trim_rows};
use super::scope::{ExecScope, Scope};
use super::sink::{sinkable_projection, SinkProjection};
use super::StageDelta;

/// The most rows a stage buffers before it runs its transform over them
/// (ADR-0555: bounded batches, low hundreds by default).
pub(crate) const CHAIN_BATCH: usize = 256;

/// The most stages one run covers. A stage's flush and finish recurse into
/// the next stage, so the run length bounds the native stack depth
/// independently of how long the statement is; clauses past the cap are
/// barriers and take the held path.
const MAX_STAGES: usize = 16;

/// What a stage does to a batch of rows, with everything only that kind of
/// stage reads.
enum Transform<'a> {
    /// A plain or `OPTIONAL` `MATCH`.
    Match {
        optional: bool,
        patterns: &'a [PathPattern],
        where_clause: Option<&'a Expr>,
        /// The sink projection of the clause after the run, set on the
        /// last stage when one is sinkable.
        projection: Option<SinkProjection<'a>>,
        /// What the stage's input rows keep (the suffix's names).
        live_in: Option<HashSet<String>>,
        /// The statement's clauses after this one: the operator ladder
        /// reads the suffix to prove answer shapes, as for the held clause.
        tail: &'a [Clause],
        /// Per-stage hoisted setup (flattened conjuncts, resolved patterns with
        /// `WalkPlans`/`RouteCaches`, schema-keyed scopes, sticky structural
        /// declines) shared across all streaming batches of this read-only stage.
        cache: Box<MatchStageCache<'a>>,
    },
    /// A projection-only `WITH`: the classification (carrying this
    /// stage's star exclusion) and the clause-loop scope the stage runs
    /// under, owned — the stage outlives the arm that classified it, so
    /// a borrowed scope would pin the clause loop's working copy against
    /// its WITH-boundary advance. The owned scope is the run's advanced
    /// working copy ([`stage_run`] steps its star exclusion after each
    /// accepted `WITH`), so the class's exclusion and the scope's are
    /// one fact, never a snapshot beside a cursor.
    With {
        class: ProjectionClass<'a>,
        scope: Option<ExecScope>,
    },
}

/// Where a stage's output goes.
enum Next<'a> {
    /// The next stage of the run.
    Stage(Box<Stage<'a>>),
    /// The aggregation of the barrier after the run.
    Fold(Box<MatchFold<'a>>),
    /// The bounded sink of the barrier after the run (ADR-0555 §3): the last
    /// stage's projected rows fold into it as they arrive.
    Sink(Box<Sink<'a>>),
    /// The vector the barrier after the run receives.
    Rows(Collector),
}

impl Next<'_> {
    /// The consumer of what a stage emits: every kind of consumer takes
    /// rows through the one [`RowFold`] contract.
    fn consumer(&self) -> &dyn RowFold {
        match self {
            Next::Stage(stage) => stage.as_ref(),
            Next::Fold(fold) => fold.as_ref(),
            Next::Sink(sink) => sink.as_fold(),
            Next::Rows(collector) => collector,
        }
    }
}

/// The run's retained output: what the barrier after the run takes as its
/// input rows, charged per row (ADR-0463).
struct Collector {
    shape: Collected,
    rows: RefCell<Vec<Row>>,
    retained: RefCell<RetainedTotal>,
}

/// What a collector's rows are, decided once at open.
enum Collected {
    /// Bindings; the set is what the barrier after the run still names,
    /// `None` keeps every binding. A `WITH`'s rows (its projection already
    /// dropped the rest) are never trimmed.
    Bindings(Option<HashSet<String>>),
    /// The sink projection's columns (their columns are the output),
    /// never trimmed.
    SinkProjected,
}

impl Collected {
    fn source(&self) -> RowSource {
        match self {
            Self::Bindings(_) => RowSource::Bindings,
            Self::SinkProjected => RowSource::SinkProjected,
        }
    }
}

impl RowFold for Collector {
    fn offer(&self, graph: &ExecGraph<'_>, mut row: Row) -> Result<()> {
        if let Collected::Bindings(Some(live)) = &self.shape {
            trim_rows(graph, std::slice::from_mut(&mut row), live);
        }
        self.retained.borrow_mut().add_row(graph, row.values())?;
        self.rows.borrow_mut().push(row);
        Ok(())
    }
}

/// A stage's PROFILE observation: the record the stage reports through —
/// the statement's site with the head clause's index — beside the facts
/// it reports (`profile_chain.rs`), one optional value whose presence is
/// the whole run's "observes itself" bit. The untimed run pays no sidecar
/// (the guarantee `StageStats`' own doc states); an observing run carries
/// one on every stage, by the one construction all stages share.
struct Observed<'a> {
    record: ParkedRecord<'a>,
    stats: StageStats,
}

/// One clause of the run: its transform, its input buffer and its consumer.
struct Stage<'a> {
    ctx: ExecCtx<'a>,
    transform: Transform<'a>,
    buffer: RefCell<Vec<Row>>,
    /// Whether the transform has run at least once.
    ran: Cell<bool>,
    next: Next<'a>,
    /// Rows offered into the stage across its batches — the head stage's
    /// figure is the head clause's offered-row fact (what its walk fed
    /// the run), the count the landing reports. A production fact, not an
    /// instrumentation one: one `Cell` add per batch, the
    /// `MatchFold::offer` and `StreamedStats::note_row` precedent.
    rows_in: Cell<u64>,
    /// The stage's PROFILE observation, present only when the run observes
    /// itself, reported once it drains.
    observed: Option<Observed<'a>>,
}

/// A run of streamed clauses after a `MATCH`: the push consumer of the
/// head clause's walk.
pub(crate) struct MatchChain<'a> {
    head: Stage<'a>,
    /// How many clauses after the head the run covers.
    stages: usize,
}

/// The stage `clauses[0]` is, or `None` when it is a barrier.
///
/// A plain `MATCH` is a stage unless the held path serves it better: the
/// fold family taking it with its aggregate, a limit cap stopping its walk,
/// or any shape a per-batch run would not serve identically. A `WITH` is a
/// stage when it only maps rows; its class reads the star exclusion off
/// the working scope the run advances — the one authority, never a
/// separately stepped cursor.
fn stage_transform<'a>(
    ctx: ExecCtx<'a>,
    clauses: &'a [Clause],
    scope: Scope<'_>,
) -> Result<Option<Transform<'a>>> {
    let value_scope = ctx.value_scope();
    match &clauses[0] {
        Clause::Match {
            optional,
            match_mode: MatchMode::DifferentRelationships,
            patterns,
            where_clause,
            search: None,
            using_index: _,
            using_join: _,
        } => {
            let optional = *optional;
            let ExecCtx { graph, params, .. } = ctx;
            // A MATCH planned as HashJoinCrossClause builds a hash table /
            // SemiMask over the whole entering row set; chopping it into
            // CHAIN_BATCH streaming batches would re-scan the unshared probe
            // side once per batch instead of once for the whole clause.
            if !optional
                && ctx.strategy(0) == Some(MatchStrategy::HashJoinCrossClause)
                && !hash_join_disabled()
            {
                return Ok(None);
            }
            if !optional {
                // The widest cap arming (one entering row) is the conservative
                // question.
                if match_limit_cap(
                    &clauses[1..],
                    patterns,
                    where_clause.as_ref(),
                    graph,
                    params,
                    None,
                )?
                .is_some()
                {
                    return Ok(None);
                }
                // The fold family answers a `MATCH` plus its aggregate in one
                // pass over the whole entering row set; a rung that would take
                // this clause keeps it out of the streaming stages.
                if fold_would_take(graph, clauses, params, value_scope)? {
                    return Ok(None);
                }
            }
            Ok(Some(Transform::Match {
                optional,
                patterns,
                where_clause: where_clause.as_ref(),
                projection: None,
                live_in: live_from(clauses),
                tail: &clauses[1..],
                cache: Box::new(MatchStageCache::new(
                    graph,
                    patterns,
                    MatchMode::DifferentRelationships,
                    where_clause.as_ref(),
                )),
            }))
        }
        Clause::With { .. } => {
            let spec = ProjectionFields::of_projection(&clauses[0])?;
            if !maps_each_row(&spec) {
                return Ok(None);
            }
            let class = super::project::classed(ctx.graph, &spec, scope)?;
            Ok(Some(Transform::With {
                class,
                scope: scope.to_owned_scope(),
            }))
        }
        _ => Ok(None),
    }
}

/// The run of stages starting at `clauses[0]`. A trailing `WITH` whose
/// barrier is not an aggregation is dropped from the run: it would only
/// feed a collector what the preceding `MATCH`'s sink projection already
/// builds.
fn stage_run<'a>(
    ctx: ExecCtx<'a>,
    clauses: &'a [Clause],
    scope: Scope<'_>,
) -> Result<(Vec<Transform<'a>>, Option<ExecScope>)> {
    // The run's working scope: cloned from the entry scope once and its
    // star exclusion advanced after each accepted `WITH` stage through
    // the scope's own classification-time advance
    // ([`ExecScope::advance_exclusion_for_with`] — the same stepping
    // [`ExecScope::advance_for_with`] performs, without the frame
    // re-publish: the chain classifies before it runs). The `WITH` a
    // stage owns is this advanced scope, so the class's exclusion and
    // the scope's are one fact — and the run's final scope is returned,
    // never dropped: the barrier after the chain consumes clauses whose
    // classification must see the advances the chain already made.
    let mut cur_scope = scope.to_owned_scope();
    let mut run = Vec::new();
    while run.len() < MAX_STAGES {
        let Some(rest) = clauses.get(run.len()..).filter(|rest| !rest.is_empty()) else {
            break;
        };
        let Some(transform) = stage_transform(
            ctx.at_clause_offset(run.len()),
            rest,
            Scope::from(cur_scope.as_ref()),
        )?
        else {
            break;
        };
        if let (Some(cur), Transform::With { class, .. }) = (&mut cur_scope, &transform) {
            cur.advance_exclusion_for_with(class.fields.items);
        }
        run.push(transform);
    }
    let mut popped = false;
    while matches!(run.last(), Some(Transform::With { .. }))
        && !streams_into_projection(clauses.get(run.len()))
        && !matches!(clauses.get(run.len()), Some(Clause::Finish))
    {
        run.pop();
        popped = true;
    }
    if popped {
        cur_scope = scope.to_owned_scope();
        if let Some(cur) = &mut cur_scope {
            for transform in &run {
                if let Transform::With { class, .. } = transform {
                    cur.advance_exclusion_for_with(class.fields.items);
                }
            }
        }
    }
    Ok((run, cur_scope))
}

/// Per-clause classification slots for one query part.
///
/// The dispatcher creates one per part ([`ClassSlots::for_part`]) and lends
/// `&ClassSlots` to every `MATCH` arm. Each target projection clause
/// (`WITH`/`RETURN`) owns its own `OnceCell<ProjectionClass<'a>>` indexed by
/// its absolute clause index in the part, so an earlier bounded sink
/// (`WITH DISTINCT …`, `WITH … ORDER BY … LIMIT …`) or streamed aggregation
/// (`WITH …, count(*)`) never blocks a later `MATCH` from opening its own
/// sink or fold on a later clause. If a speculative arm (such as fused WCOJ)
/// initializes a target clause's slot and declines, the fallback arm for the
/// same target clause reuses that `ProjectionClass`.
pub(crate) struct ClassSlots<'a> {
    slots: Box<[OnceCell<ProjectionClass<'a>>]>,
}

impl<'a> ClassSlots<'a> {
    pub(crate) fn for_part(clause_count: usize) -> Self {
        Self {
            slots: (0..clause_count).map(|_| OnceCell::new()).collect(),
        }
    }

    /// Allocate per-clause slots only when the part contains a `MATCH` clause
    /// that can index into them; parts without `MATCH` (e.g. scalar `CALL {}`
    /// or `WHEN` bodies) pay zero heap allocation.
    pub(crate) fn for_clauses(clauses: &[Clause]) -> Self {
        if clauses.iter().any(|c| matches!(c, Clause::Match { .. })) {
            Self::for_part(clauses.len())
        } else {
            Self {
                slots: Box::default(),
            }
        }
    }

    pub(crate) fn slot(&self, clause_idx: usize) -> &OnceCell<ProjectionClass<'a>> {
        &self.slots[clause_idx]
    }
}

/// Open the pipeline for the `MATCH` at `clauses[0]` (at absolute index
/// `base_idx` in the query part): the stages that follow it, ending at the
/// first barrier. `record` is the statement's PROFILE site paired with the
/// head clause's index (the consumed stages report at `head clause + 1 +
/// position`), `None` for an untimed run. `None` when no clause after the
/// head streams. The caller has already decided the head streams to no
/// other consumer (no cap or fold) and is not a `SEARCH` (`MATCH` and
/// `OPTIONAL MATCH` both stream). `slots` is the part's per-clause
/// classification slots.
pub(crate) fn open_match_chain<'a>(
    ctx: ExecCtx<'a>,
    clauses: &'a [Clause],
    slots: &'a ClassSlots<'a>,
    base_idx: usize,
    scope: Scope<'_>,
    record: Option<ParkedRecord<'a>>,
) -> Result<Option<MatchChain<'a>>> {
    let (mut transforms, run_scope) = stage_run(ctx.at_clause_offset(1), &clauses[1..], scope)?;
    let stages = transforms.len();
    if stages == 0 {
        return Ok(None);
    }
    let ExecCtx { graph, params, .. } = ctx;
    let after = clauses.get(1 + stages);
    let after_idx = base_idx + 1 + stages;
    let terminal = match after {
        Some(Clause::Finish) => Next::Sink(Box::new(Sink::count_only())),
        Some(next) => {
            // The barrier's fold classifies under the run's advanced
            // scope — the WITH boundaries the chain consumed are already
            // stepped past it, exactly as the clause loop's own scope
            // will be when the barrier's clause runs.
            match open_match_fold(
                graph,
                Some(next),
                slots.slot(after_idx),
                params,
                Scope::from(run_scope.as_ref()),
            )? {
                Some(fold) => Next::Fold(Box::new(fold)),
                None => {
                    // A last `MATCH` owns the barrier's sink projection. When that
                    // barrier has a bounded form, the sink takes ownership of the
                    // projection so the last stage pushes raw matched rows straight
                    // into the sink (no per-batch `Vec<Row>` accumulation, and
                    // key-before-project on `TopKWindow`); every other barrier
                    // keeps the projection on the stage and collects into
                    // `Collector`.
                    let mut sink = None;
                    let mut collector = Collector {
                        shape: Collected::Bindings(None),
                        rows: RefCell::new(Vec::new()),
                        retained: RefCell::new(graph.retain_bytes(0)?),
                    };
                    if let Some(Transform::Match { projection, .. }) = transforms.last_mut() {
                        *projection = sinkable_projection(graph, next);
                        if projection.is_some() {
                            sink = open_sink(ctx, next, slots.slot(after_idx), projection)?;
                            if sink.is_some() {
                                *projection = None;
                            } else {
                                collector.shape = Collected::SinkProjected;
                            }
                        } else {
                            collector.shape =
                                Collected::Bindings(live_from(&clauses[1 + stages..]));
                        }
                    }
                    match sink {
                        Some(sink) => Next::Sink(Box::new(sink)),
                        None => Next::Rows(collector),
                    }
                }
            }
        }
        None => {
            let mut collector = Collector {
                shape: Collected::Bindings(None),
                rows: RefCell::new(Vec::new()),
                retained: RefCell::new(graph.retain_bytes(0)?),
            };
            if matches!(transforms.last(), Some(Transform::Match { .. })) {
                collector.shape = Collected::Bindings(live_from(&clauses[1 + stages..]));
            }
            Next::Rows(collector)
        }
    };
    // Built back to front: each stage owns the stage after it. The
    // observation is one value cloned into every stage — the record the
    // stage reports through beside its own sidecar — so "this run observes
    // itself" has one owner, the `Option`'s presence, agreed on by
    // construction and never re-derived.
    let mut run = transforms.into_iter().rev();
    let last = run.next().expect("a non-empty run");
    let stage = |transform, next| Stage {
        ctx,
        transform,
        buffer: RefCell::new(Vec::new()),
        ran: Cell::new(false),
        next,
        rows_in: Cell::new(0),
        observed: record.clone().map(|record| Observed {
            record,
            stats: StageStats::new(),
        }),
    };
    let head = run.fold(stage(last, terminal), |after, transform| {
        stage(transform, Next::Stage(Box::new(after)))
    });
    Ok(Some(MatchChain { head, stages }))
}

impl<'a> Stage<'a> {
    /// Run the transform over the buffered rows and pass what it emits on.
    fn flush(&self, graph: &ExecGraph<'_>) -> Result<()> {
        self.window(graph, || self.run_batch(graph))
    }

    /// Run `work` inside the stage's PROFILE window when the run observes
    /// itself, bare otherwise — the one place the sidecar's presence
    /// decides, so `flush` and `finish` state only what they wrap.
    fn window<T>(&self, graph: &ExecGraph<'_>, work: impl FnOnce() -> Result<T>) -> Result<T> {
        match &self.observed {
            Some(observed) => observed.stats.window(graph, work),
            None => work(),
        }
    }

    /// One transform run: the buffered batch through the transform, its
    /// output offered to the consumer. The PROFILE window — the batch
    /// flush, or the drain inside [`Stage::finish`] — is the caller's, so
    /// the stats' windows nest exactly once per run; the walk-start swap
    /// lives in the window (`profile_chain.rs`), and a `MATCH` transform
    /// captures its own first walk start while its ladder holds the slot.
    fn run_batch(&self, graph: &ExecGraph<'_>) -> Result<()> {
        let mut batch = std::mem::take(&mut *self.buffer.borrow_mut());
        graph.check_cancelled()?;
        let entering = !self.ran.get() && !batch.is_empty();
        self.ran.set(true);
        self.rows_in.set(self.rows_in.get() + batch.len() as u64);
        let stats = self.observed.as_ref().map(|observed| &observed.stats);
        // The stage's consumer, wrapped to count at the emission boundary
        // when the run observes itself: a fold consumer takes rows as they
        // are offered, so the transform's returned vector holds none of
        // them and cannot be the count.
        let next_consumer = self.next.consumer();
        let counting;
        let consumer: &dyn RowFold = if let Some(stats) = stats {
            counting = CountingFold::new(next_consumer, stats);
            &counting
        } else {
            next_consumer
        };
        let rows = match &self.transform {
            Transform::Match {
                optional,
                patterns,
                where_clause,
                projection,
                live_in,
                tail,
                cache,
            } => {
                // ADR-0895: an `OPTIONAL MATCH` stage's filter starts when
                // the first outer row enters it, whether or not its pattern
                // matches anything for that row.
                if let (true, true, Some(where_expr)) = (entering, *optional, where_clause) {
                    judge_entering_filter(self.ctx, where_expr)?;
                }
                if let Some(live) = live_in {
                    trim_rows(graph, &mut batch, live);
                }
                // A stage hands its walk its downstream consumer (the next
                // stage, an aggregation fold, or a bounded sink) as the fold,
                // so the walk pushes row by row and never materializes a
                // batch's expanded output. Only a collector (`Next::Rows`)
                // takes the returned rows (sink-projected when attached).
                let fold = (!matches!(self.next, Next::Rows(_))).then_some(consumer);
                let LadderRun { rows, facts } = run_match_operator_ladder(
                    self.ctx,
                    batch,
                    MatchClauseInputs {
                        optional: *optional,
                        match_mode: MatchMode::DifferentRelationships,
                        patterns,
                        where_clause: *where_clause,
                    },
                    None,
                    projection.as_ref(),
                    tail,
                    fold,
                    None,
                    Some(cache.as_ref()),
                )?;
                if let Some(stats) = stats {
                    stats.note_facts(facts);
                    stats.note_start(super::take_walk_start());
                }
                rows
            }
            Transform::With { class, scope } => {
                // The frame is published from the transform's own scope —
                // the one authority the run advances — never the class's
                // classification-time snapshot of the same set: the one
                // scoped-batch seam ([`super::project::project_scoped_batch`])
                // states it.
                project_scoped_batch(self.ctx, class, Scope::from(scope.as_ref()), batch, false)?
            }
        };
        rows.into_iter()
            .try_for_each(|row| consumer.offer(graph, row))
    }

    /// Run the remaining buffered rows, then close the stages after this
    /// one. A stage that never ran still runs its transform once over no
    /// rows, as the held clause does. One PROFILE window covers the whole
    /// drain — this stage's last batch and every downstream stage's — so
    /// the stage's totals keep covering everything downstream did.
    fn finish(&self, graph: &ExecGraph<'_>) -> Result<()> {
        self.window(graph, || self.drain(graph))
    }

    /// The drain itself: this stage's last batch, then the stages after
    /// it closing in turn.
    fn drain(&self, graph: &ExecGraph<'_>) -> Result<()> {
        if !self.buffer.borrow().is_empty() || !self.ran.get() {
            self.run_batch(graph)?;
        }
        match &self.next {
            Next::Stage(stage) => stage.finish(graph),
            Next::Fold(_) | Next::Sink(_) | Next::Rows(_) => Ok(()),
        }
    }

    /// Report this stage's own consumed-clause facts, tail-first: the
    /// stage after it reports first and hands its totals back as exactly
    /// the subtrahend — the downstream stage's totals contain every stage
    /// below it, so summing the tail would count each deeper stage twice —
    /// then this stage's record reports its own facts (its totals minus
    /// that subtrahend, keyed `head clause + 1 + position`, `position`
    /// counting from the head stage). The terminal stage's record carries
    /// the retention its collector or sink holds until the barrier
    /// consumes it — the container's own charged total, the one figure
    /// both terminal forms report; every other stage's in-flight batch is
    /// bounded and reports zero. Returns the stage's window totals for the
    /// stage above (the head's, the arm's own delta to subtract); `None`
    /// on an untimed run, which reports nothing and neither traverses the
    /// stages nor reads the terminal's bytes.
    fn report(&self, position: usize) -> Option<StageDelta> {
        let Some(observed) = &self.observed else {
            return None;
        };
        let (downstream, memory_bytes) = match &self.next {
            Next::Stage(next) => (
                next.report(position + 1)
                    .expect("an observing run carries every stage's sidecar"),
                0,
            ),
            Next::Sink(sink) => (StageDelta::default(), sink.retained_bytes()),
            Next::Rows(collector) => (StageDelta::default(), collector.retained.borrow().total()),
            Next::Fold(_) => (StageDelta::default(), 0),
        };
        Some(observed.stats.report(
            &observed.record.site,
            observed.record.clause + 1 + position,
            downstream,
            memory_bytes,
        ))
    }
}

impl RowFold for Stage<'_> {
    fn offer(&self, graph: &ExecGraph<'_>, row: Row) -> Result<()> {
        let full = {
            let mut buffer = self.buffer.borrow_mut();
            buffer.push(row);
            buffer.len() >= CHAIN_BATCH
        };
        if full {
            self.flush(graph)?;
        }
        Ok(())
    }

    /// A rung's finished container headed to a stage is retained until it
    /// is offered; the pipeline bounds that figure as the held path did.
    fn offer_container(&self, graph: &ExecGraph<'_>, rows: Vec<Row>) -> Result<()> {
        charge_and_fold(self, graph, rows)
    }
}

impl<'a> MatchChain<'a> {
    /// Run what is still buffered through every stage and hand the run's
    /// [`Landing`] back with its PROFILE evidence beside it: the head
    /// clause's offered-row count (the head stage's input count, complete
    /// only once the drain has flushed its last batch, so it is read here
    /// and never before), the covered-clause count, what the terminal
    /// left, and — only when the run observes itself — the run's window
    /// totals for the arm's delta to subtract. The consumed stages'
    /// PROFILE records are written in the same tail-first report, before
    /// the terminal's rows leave the run — the terminal stage's record
    /// carries the bytes its collector retains.
    fn finish(self, graph: &ExecGraph<'_>) -> Result<(Option<StageDelta>, Landing<'a>)> {
        self.head.finish(graph)?;
        let offered = self.head.rows_in.get();
        // The one tail-first report walk: each consumed stage's own record
        // (its totals minus the immediate downstream stage's), and the
        // head's window totals — which contain every stage below it — back
        // as the arm's own delta to subtract, so the head clause's record
        // states its own clause's work and never the run's. PROFILE's own
        // evidence, produced only when the run observes itself; an untimed
        // run reports nothing and neither traverses the stages nor reads
        // the terminal's bytes. The landing stays production-only.
        let observed = self.head.report(0);
        let mut stage = self.head;
        let kind = loop {
            match stage.next {
                Next::Stage(next) => stage = *next,
                Next::Fold(fold) => break LandingKind::Folded(Box::new((*fold).into_parts().0)),
                Next::Sink(sink) => break sink.finish().kind,
                Next::Rows(collector) => {
                    let mut rows = collector.rows.into_inner();
                    Row::share_schemas(&mut rows);
                    break LandingKind::Rows {
                        rows,
                        source: collector.shape.source(),
                    };
                }
            }
        };
        Ok((
            observed,
            Landing {
                offered,
                consumed: self.stages,
                kind,
            },
        ))
    }
}

impl RowFold for MatchChain<'_> {
    fn offer(&self, graph: &ExecGraph<'_>, row: Row) -> Result<()> {
        self.head.offer(graph, row)
    }

    fn offer_container(&self, graph: &ExecGraph<'_>, rows: Vec<Row>) -> Result<()> {
        self.head.offer_container(graph, rows)
    }
}

/// What takes a `MATCH`'s rows as they are emitted instead of the clause
/// collecting them: the aggregation of a following aggregating
/// `WITH`/`RETURN`, or the run of stages after it.
// The chain's PROFILE window totals (one `StageDelta`, now carrying the memo
// counters) put its size past the lint's variant-difference budget; a consumer
// is built once per clause and moves by value, so boxing it buys nothing.
#[allow(clippy::large_enum_variant)]
pub(crate) enum MatchConsumer<'a> {
    Fold(MatchFold<'a>),
    Chain(MatchChain<'a>),
    Sink(Sink<'a>),
}

/// What a consumer leaves for the clause after the clauses it covered:
/// the two facts every landing shares — the rows the head clause's walk
/// offered the consumer (its PROFILE row count, the same fact for a
/// directly fed fold and for a run of stages) and the clauses the run
/// covered — plus what the terminal left.
pub(crate) struct Landing<'a> {
    pub(crate) offered: u64,
    pub(crate) consumed: usize,
    pub(crate) kind: LandingKind<'a>,
}

/// The terminal's own leaving: the rows went into an aggregation, or the
/// last stage's retained output (the terminal stage's PROFILE record
/// reports the retention its collector held until the barrier consumed
/// it).
pub(crate) enum LandingKind<'a> {
    Folded(Box<Aggregation<'a>>),
    Rows { rows: Vec<Row>, source: RowSource },
}

/// The consumer for the uncapped `MATCH` or `OPTIONAL MATCH` at `clauses[0]`,
/// or `None` when its rows are collected. An aggregating clause right after
/// takes them directly; otherwise the stages after it do — under PROFILE
/// too. PROFILE observes the streamed run instead of holding the path —
/// through the head clause's offered-row count and each consumed stage's
/// own facts (`StageStats`) — because a held path under PROFILE would
/// materialize the clause's whole output, changing the memory shape of the
/// very statement PROFILE reports.
pub(crate) fn open_match_consumer<'a>(
    ctx: ExecCtx<'a>,
    clauses: &'a [Clause],
    slots: &'a ClassSlots<'a>,
    base_idx: usize,
    scope: Scope<'_>,
    record: Option<ParkedRecord<'a>>,
) -> Result<Option<MatchConsumer<'a>>> {
    let ExecCtx { graph, params, .. } = ctx;
    if matches!(clauses.get(1), Some(Clause::Finish)) {
        return Ok(Some(MatchConsumer::Sink(Sink::count_only())));
    }
    if let Some(next) = clauses.get(1) {
        if let Some(fold) =
            open_match_fold(graph, Some(next), slots.slot(base_idx + 1), params, scope)?
        {
            return Ok(Some(MatchConsumer::Fold(fold)));
        }
    }
    if let Some(chain) = open_match_chain(ctx, clauses, slots, base_idx, scope, record)? {
        return Ok(Some(MatchConsumer::Chain(chain)));
    }
    // No intermediate stage: a named `DISTINCT` or an `ORDER BY … LIMIT`
    // right after the head folds the head's rows into the bounded sink, the
    // sink projection evaluating the items per row.
    let Some(next) = clauses.get(1) else {
        return Ok(None);
    };
    let mut projection = sinkable_projection(graph, next);
    Ok(open_sink(ctx, next, slots.slot(base_idx + 1), &mut projection)?.map(MatchConsumer::Sink))
}

impl<'a> MatchConsumer<'a> {
    /// The push contract the head clause's walk offers its rows to.
    pub(crate) fn as_fold(&self) -> &dyn RowFold {
        match self {
            MatchConsumer::Fold(fold) => fold,
            MatchConsumer::Chain(chain) => chain,
            MatchConsumer::Sink(sink) => sink.as_fold(),
        }
    }

    /// Close the consumer once the head clause has emitted everything:
    /// the landing, and — only when a run of stages observed itself — its
    /// window totals (a directly fed fold's offer-time grouping is the
    /// head clause's own work, the established fold semantics, so a fold
    /// lands no evidence).
    pub(crate) fn finish(self, graph: &ExecGraph<'_>) -> Result<(Option<StageDelta>, Landing<'a>)> {
        match self {
            MatchConsumer::Fold(fold) => {
                let (aggregation, offered) = fold.into_parts();
                Ok((
                    None,
                    Landing {
                        offered,
                        consumed: 0,
                        kind: LandingKind::Folded(Box::new(aggregation)),
                    },
                ))
            }
            MatchConsumer::Chain(chain) => chain.finish(graph),
            MatchConsumer::Sink(sink) => Ok((None, sink.finish())),
        }
    }
}
