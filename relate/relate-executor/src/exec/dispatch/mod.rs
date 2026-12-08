//! Clause dispatchers: `run_clauses` (write path) and
//! `execute_part_read_seeded` (read path).

use std::collections::BTreeMap;

use relate_core::{Error, Result, Value};
use relate_ir::Clause;

use crate::consumer::StreamSink;
use crate::ctx::{ExecCtx, PartStrategies, QueryCtx};
use crate::graph::QueryStats;
use crate::metrics::{ParkedRecord, PlanMetricsSite};
use crate::overlay::ExecGraph;
use crate::row::Row;

mod handoff;
mod pre_loop;
pub(crate) mod read_parts;

use handoff::{
    call_product_parks, defer_produced, is_graph_reader, park_and_defer, projection_follows,
    write_and_defer,
};
use pre_loop::{run_generator_batches, stats_short_circuit_gate};

use super::aggregate::Aggregation;
use super::batch_tail::generator_seeded_tail;
use super::call::{
    call_subquery_feed, exec_call_in_transactions, exec_call_subquery, exec_conditional,
    SubquerySpec,
};
use super::catalog::{catalog_result, execute_catalog};
use super::catalog_show::show_indexes_result;
use super::clause_arms::{create_from_stream, exec_delete, exec_merge, exec_remove, exec_set};
use super::conditional_branches::ConditionalBranches;
use super::ddl::{exec_create_index, exec_drop_index};
use super::feed::RowStream;
use super::foreach::exec_foreach;
use super::load_csv::{exec_load_csv, load_csv_feed, LoadCsvSpec};
use super::match_arm::exec_match_arm;
use super::match_chain::ClassSlots;
use super::match_clause::LadderFacts;
use super::procedures::{exec_call_clause, CallClauseOut, CallPipeline, CallSpec};
use super::profile_tick::{finish_parked_feed, profile_tick, ProfileTick};
use super::project::{
    classed, project_rows, return_result, stream_terminal_return, stream_with,
    streams_mapping_with, ProjectionInput, RowSource, TerminalProjection,
};
use super::scope::{carry_scope_bindings, star_scope_names, ExecScope, ProjectionFields};
use super::unwind::unwind_feed;
use super::{QueryResult, RowFeed};

/// Read/write mode for the unified clause dispatcher. Both clause loops —
/// the write-capable [`run_clauses`] and the read-only
/// [`read_parts::execute_part_read_seeded`] — are the same loop over the
/// same `Clause` arms; the mode only decides whether write clauses run or
/// are rejected and which stats a `RETURN` reports. Clause-independent
/// concerns (the loop-top cancellation check, per-clause dispatch) live in
/// exactly one place: [`run_clause_loop`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ClauseMode {
    Read,
    Write,
}

impl ClauseMode {
    fn is_read(self) -> bool {
        matches!(self, ClauseMode::Read)
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_clauses(
    graph: &ExecGraph<'_>,
    clauses: &[Clause],
    params: &BTreeMap<String, Value>,
    rows: Vec<Row>,
    qctx: QueryCtx<'_>,
    profile: Option<PlanMetricsSite<'_>>,
    scope: Option<&ExecScope>,
    strategies: Option<PartStrategies<'_>>,
) -> Result<(Vec<Row>, Option<QueryResult>)> {
    run_clauses_mode(
        graph,
        ClauseMode::Write,
        clauses,
        params,
        rows,
        qctx,
        profile,
        scope,
        Terminal::Land,
        strategies,
    )
}

/// The subquery-body variant of [`run_clauses`]: `scope` carries the
/// bindings an importing subquery (`CALL (vars) { … }`, `CALL(*) { … }`,
/// an expression subquery) keeps visible for the whole body — an
/// [`ExecScope`], so VALUE definitions surrounding or inside the body ride
/// the same channel, their names and star exclusion beside the bindings.
/// Cypher does not let a body `WITH` drop them, and the value is constant
/// across the body's rows, so the clause loop re-attaches a missing scope
/// binding after every `WITH` projection (`carry_scope_bindings`).
/// Threading the items through the `WITH` instead would make an injected
/// import a grouping key, which loses the keyless aggregation's identity
/// row over an emptied input.
pub(crate) fn run_nested_clauses(
    graph: &ExecGraph<'_>,
    clauses: &[Clause],
    params: &BTreeMap<String, Value>,
    rows: Vec<Row>,
    qctx: QueryCtx<'_>,
    scope: Option<&ExecScope>,
) -> Result<(Vec<Row>, Option<QueryResult>)> {
    graph.nested_evals().tick()?;
    run_clauses_mode(
        graph,
        ClauseMode::Write,
        clauses,
        params,
        rows,
        qctx,
        None,
        scope,
        Terminal::Land,
        None,
    )
}

/// Where a clause loop's terminal `RETURN` delivers (ADR-0682): landed into
/// the part's rows, or handed batch by batch to the statement's consumer.
/// `Stream` is constructed only by
/// [`read_parts::execute_part_read_streamed`], over a part
/// [`read_parts::streamable_part`] admitted, with no PROFILE site and no
/// enclosing scope — so the loop's remaining question is the per-run one:
/// whether the RETURN's input can take the per-batch form.
pub(super) enum Terminal<'s, 'a> {
    Land,
    Stream(&'s mut StreamSink<'a>),
}

#[allow(clippy::too_many_arguments)]
fn run_clauses_mode(
    graph: &ExecGraph<'_>,
    mode: ClauseMode,
    clauses: &[Clause],
    params: &BTreeMap<String, Value>,
    rows: Vec<Row>,
    qctx: QueryCtx<'_>,
    profile: Option<PlanMetricsSite<'_>>,
    scope: Option<&ExecScope>,
    terminal: Terminal<'_, '_>,
    strategies: Option<PartStrategies<'_>>,
) -> Result<(Vec<Row>, Option<QueryResult>)> {
    let scope = scope.filter(|scope| !scope.is_empty());
    let value_consts = scope.map(ExecScope::value_consts_row);
    let ctx = ExecCtx::new(graph, params)
        .with_principal(qctx.principal)
        .with_strategies(strategies)
        .with_scope_consts(value_consts.as_ref().unwrap_or(crate::ctx::empty_row()));
    if profile.is_none() {
        if let Some((rows, result)) = stats_short_circuit_gate(ctx, clauses, &rows, scope)? {
            return Ok((rows, result));
        }
        if let Some(head) = generator_seeded_tail(clauses) {
            return run_generator_batches(mode, ctx.at_clause_offset(1), head, rows, qctx, scope);
        }
    }
    run_clause_loop(ctx, mode, clauses, rows, qctx, profile, scope, terminal)
}

#[allow(clippy::too_many_arguments)]
/// The clause loop itself, shared by every entry: the two dispatcher
/// modes ([`run_clauses_mode`]) and the ADR-0641 batch-major driver
/// ([`run_generator_batches`]) all run their clauses through this one
/// loop, so the loop-top cancellation check, the eager clause boundary
/// (ADR-0793), per-clause dispatch and the shared clause-exit tail live
/// in exactly one place. The loop takes the statement's `ctx` whole —
/// graph and params are its fields, so no entry re-spells them — and
/// owns the one working [`ExecScope`] its clauses run under: seeded from
/// the entry's scope, its star exclusion advanced once per consumed
/// `WITH` at the loop tail ([`ExecScope::advance_for_with`], which
/// re-publishes the graph's active value frame in the same operation),
/// and passed whole to every arm — an importing subquery's or VALUE
/// definitions' bindings re-attached after every `WITH` and the
/// exclusion kept current as the clauses advance.
pub(super) fn run_clause_loop(
    ctx: ExecCtx<'_>,
    mode: ClauseMode,
    clauses: &[Clause],
    rows: Vec<Row>,
    qctx: QueryCtx<'_>,
    profile: Option<PlanMetricsSite<'_>>,
    scope: Option<&ExecScope>,
    mut terminal: Terminal<'_, '_>,
) -> Result<(Vec<Row>, Option<QueryResult>)> {
    let graph = ctx.graph;
    let params = ctx.params;
    let mut scope = scope.filter(|scope| !scope.is_empty()).cloned();
    let _value_guard = scope.as_ref().map(|scope| scope.publish(graph));
    let mut last_result: Option<QueryResult> = None;
    let mut clause_i = 0;
    // Set to `SinkProjected` when the clause just run left the next
    // projection's columns already evaluated in its rows (the match sink,
    // which only ever feeds the clause immediately after it) and read by that
    // projection one iteration later. The rows carry no marker of their own,
    // so a user alias can never forge this state; the dispatcher is its one
    // authority.
    let mut rows_source = RowSource::Bindings;
    // A generator clause (`UNWIND`, `LOAD CSV`, `CALL { … }`) whose follower
    // is a `WITH`/`RETURN` is not run as a clause of its own: its generator
    // becomes this loop's one stream slot, and the projection pulls rows
    // from it, so the rows are never held. Every projection is such a
    // consumer now — its own classification decides fold against collect —
    // so the dispatcher reads only whether a projection follows, never
    // which shape folds. The stream carries the generator's own statistics
    // and PROFILE position, so each streamed generator reports its own facts
    // once the consumer has drained it. A generator followed by any other
    // clause emits its rows into the inter-clause stream instead.
    //
    // The one value the next projection can also consume is the aggregation
    // a streamed `MATCH` already folded its rows into: not a row stream, so
    // it has its own slot, filled only when the match sink answers with a
    // fold. The `MATCH` consumer's `ORDER BY` plan is borrowed for as long
    // as the fold lives, so the slot sits after the cell that holds it
    // (dropped last).
    let slots = ClassSlots::for_part(clauses.len());
    let mut folded: Option<Aggregation<'_>> = None;
    // The one input the clause arms are threaded with (ADR-0660). The held
    // container is the common producer form: each arm drains it through the
    // batch protocol and hands its output back as the next stream — or
    // parks a fused generator in this same slot.
    let mut stream = RowStream::held(rows);
    while clause_i < clauses.len() {
        let i = clause_i;
        let clause = &clauses[i];
        graph.check_cancelled()?;
        // The eager clause boundary (ADR-0793): a clause that reads the
        // graph never runs while its input stream still carries pending
        // writes. The write barrier emits each batch lazily, so a reader
        // dispatched over it observes only the batches pulled so far and
        // diverges from the statement's serial semantics — a CREATE-then-
        // MERGE creates a second node for a key whose batch has not
        // landed. The boundary drains the stream first — every remaining
        // write batch lands, the drained rows one retained container
        // charged per ADR-0463 — so every clause sees the fully-written
        // graph of all preceding clauses. A reader over a stream with no
        // pending writes keeps streaming: the hold is paid only when
        // writes actually pend, so the ADR-0555/0660 streaming shapes
        // (an `UNWIND` feed into `MERGE`) are unchanged.
        if stream.has_pending_writes() && is_graph_reader(clause) {
            stream = RowStream::held(stream.drain()?);
        }
        let rows_from = std::mem::replace(&mut rows_source, RowSource::Bindings);
        // The bundled PROFILE fact (ADR-0344 phase 2 + metric fields):
        // the site's presence decides the per-clause tick — the sink it
        // carries, its position, and the arm-start snapshots (clock, store
        // reads, phase times, expression bytes) — through one branch, never
        // an `Instant` or a counter read on the off-path. The site bundles the sink with
        // its position, so both half-states (a tick with no sink, a sink
        // with no position) are unrepresentable.
        let mut metrics_tick = profile.map(|site| profile_tick(graph, site));
        // The clause's parked PROFILE record, built once per iteration
        // beside the tick it shares the site with: the one position value
        // every parked form below reports through, so "this clause is
        // PROFILEd" is spelled once per clause — the feed builders'
        // `profiled` flag and the record derive from the same value.
        let record = profile.map(|site| ParkedRecord::at(site, i));
        // The two MATCH fast paths (the search MATCH and the folded
        // MATCH) consume more than this clause; `skip` carries how many
        // extra clauses they swallowed past `i` (0 for the ordinary
        // one-clause advance). Recording and advancing happen once, at
        // the shared tail.
        let mut skip = 0;
        // The operator that served this clause's `MATCH` (LABS-1117) — the
        // single source both PROFILE facts project from (`batched` and the
        // rung). `None` exactly when no `MATCH` operator ran: a non-`MATCH`
        // clause; a `MATCH` a fold answered (`try_match_folds`, e.g. a
        // boolean or walk count); and a `MATCH` inside a nested evaluation
        // (which has its own loop). A `SEARCH` `MATCH` sets `Rung(Walker)`:
        // it runs the per-row walker directly, so its rung is the walker.
        // Carries the ladder's other fact too (LABS-1437): why the frontier
        // family did not serve the clause, returned beside the operator.
        let mut clause_ladder: Option<LadderFacts> = None;
        // The read path's one admission rule, asked once per clause before
        // any clause arm runs: the policy names the message, the dispatcher
        // only reports it. The clause match below therefore holds clause arms
        // and nothing else.
        if mode.is_read() {
            if let Some(reason) = super::read_path_rejection(clause) {
                return Err(Error::semantic(reason));
            }
        }
        stream = match clause {
            Clause::Catalog(command) => {
                let rows = execute_catalog(graph, command, stream.drain()?, params, qctx)?;
                // Only row-producing catalog commands (the SHOW family and
                // TERMINATE TRANSACTIONS) project their rows — `catalog_result`
                // returns `None` for schema/admin DDL, leaving `last_result`
                // unset so the part finishes with zero rows and zero columns
                // (Neo4j parity, CIP-161).
                if i + 1 == clauses.len() {
                    last_result = catalog_result(graph, &rows, command);
                }
                RowStream::held(rows)
            }
            Clause::Create { patterns } => {
                // The input policy (whole-input hold vs the barrier) lives
                // in the create arm, beside the hoisting that needs it; the
                // arm's own stream reports the clause's rows.
                defer_produced(
                    create_from_stream(graph, stream, patterns, params, record)?,
                    &mut metrics_tick,
                )
            }
            Clause::CreateIndex {
                name,
                if_not_exists,
                label,
                property,
            } => {
                exec_create_index(graph, name.as_deref(), *if_not_exists, label, property)?;
                stream
            }
            Clause::DropIndex { if_exists, target } => {
                exec_drop_index(graph, *if_exists, target)?;
                stream
            }
            Clause::ShowIndexes => {
                last_result = Some(show_indexes_result(graph)?);
                // A terminal that answers the part directly walks no rows:
                // the input stream stops here.
                stream.stop()?;
                stream
            }
            Clause::Finish => {
                last_result = Some(QueryResult::intermediate(
                    Vec::new(),
                    Vec::new(),
                    QueryStats::default(),
                ));
                stream.stop()?;
                stream
            }
            // The same parking as a streamed `UNWIND`: a `LOAD CSV` whose
            // follower is a projection has its generator parked and the
            // consumer pulls one row per record, so neither the records nor
            // the rows are ever held (ADR-0555).
            Clause::LoadCsv {
                with_headers,
                url,
                variable,
                field_terminator,
            } if projection_follows(clauses.get(i + 1)) => {
                let spec = LoadCsvSpec {
                    with_headers: *with_headers,
                    url,
                    variable,
                    field_terminator: field_terminator.as_deref(),
                };
                park_and_defer(
                    load_csv_feed(ctx, stream.drain()?, spec, record.is_some())?,
                    record,
                    &mut metrics_tick,
                )
            }
            Clause::LoadCsv {
                with_headers,
                url,
                variable,
                field_terminator,
            } => RowStream::held(exec_load_csv(
                ctx,
                stream.drain()?,
                LoadCsvSpec {
                    with_headers: *with_headers,
                    url,
                    variable,
                    field_terminator: field_terminator.as_deref(),
                },
            )?),
            // The `CALL { … }` product as the feed spine's one driver
            // (ADR-0555): `IN TRANSACTIONS` owns its batching and commits
            // and emits its batches as its own stream (ADR-0660's `retain`
            // disposition); otherwise a projection follower
            // parks the product — the consumer pulls one merged row at a
            // time, so peak memory is one outer row's body result, not the
            // input count times it — and every other consumer holds it
            // charged (ADR-0463).
            Clause::CallSubquery {
                query,
                optional,
                scope,
                in_transactions,
                ..
            } => {
                let spec = SubquerySpec {
                    query,
                    optional: *optional,
                    scope,
                };
                if let Some(tx) = in_transactions.as_ref() {
                    let out =
                        exec_call_in_transactions(graph, stream, spec, tx, params, qctx, record)?;
                    // The stream reports the call's own PROFILE record
                    // once its consumer drains or stops it, never a zero
                    // probe at this tail.
                    defer_produced(out, &mut metrics_tick)
                } else if call_product_parks(clauses.get(i + 1), clause) {
                    park_and_defer(
                        call_subquery_feed(ctx, qctx, stream.drain()?, spec, record.is_some())?,
                        record,
                        &mut metrics_tick,
                    )
                } else {
                    RowStream::held(exec_call_subquery(ctx, qctx, stream.drain()?, spec)?)
                }
            }
            Clause::Conditional {
                branches,
                else_query,
            } => {
                let (new_rows, result) = exec_conditional(
                    graph,
                    stream.drain()?,
                    &ConditionalBranches::new(branches, else_query.as_deref()),
                    params,
                    qctx,
                    scope.as_ref(),
                )?;
                last_result = Some(result);
                RowStream::held(new_rows)
            }
            Clause::Foreach {
                variable,
                list,
                clauses,
            } => {
                let foreach_scope = scope.clone();
                write_and_defer(
                    stream,
                    record,
                    move |rows| {
                        exec_foreach(
                            ctx,
                            &rows,
                            variable,
                            list,
                            clauses,
                            qctx,
                            foreach_scope.as_ref(),
                        )?;
                        Ok(rows)
                    },
                    &mut metrics_tick,
                )?
            }
            Clause::Use { .. } => stream,
            Clause::Match { .. } => {
                let mut arm = exec_match_arm(
                    ctx,
                    stream.drain()?,
                    clauses,
                    i,
                    &slots,
                    scope.as_ref(),
                    profile,
                )?;
                last_result = arm.last_result.or(last_result);
                skip = arm.skip;
                clause_ladder = arm.ladder;
                if let Some(fold) = arm.folded.take() {
                    // A folded MATCH is always consumed by the very next
                    // clause (a `WITH`/`RETURN`, the only shapes a fold
                    // lands), so the slot is empty here: a fold meeting an
                    // occupied slot is an engine wiring error, never a
                    // silent precedence.
                    if folded.is_some() {
                        return Err(Error::internal(
                            "a folded MATCH met a feed that was never consumed",
                        ));
                    }
                    folded = Some(fold);
                }
                rows_source = arm.rows_source;
                if let Some(tick) = metrics_tick.as_mut() {
                    tick.streamed = arm.streamed;
                }
                RowStream::held(arm.rows)
            }
            Clause::Merge {
                pattern,
                on_create,
                on_match,
            } => write_and_defer(
                stream,
                record,
                |rows| exec_merge(graph, rows, pattern, on_create, on_match, params),
                &mut metrics_tick,
            )?,
            Clause::Delete {
                detach,
                expressions,
            } => {
                // DELETE's rels-before-nodes is a whole-clause invariant: a
                // row's relationship delete may be the one detaching a node
                // a later row deletes (`DELETE r0, n`), so the arm holds its
                // driving input and resolves every row's targets before the
                // first node delete — one delete_values pass, never a
                // per-batch split (ADR-0676; the spec corpus's Set pin). The
                // held stream records through the shared clause-exit tail,
                // the `Match` arm's shape.
                RowStream::held(exec_delete(
                    graph,
                    stream.drain()?,
                    *detach,
                    expressions,
                    params,
                )?)
            }
            Clause::Set { items } => write_and_defer(
                stream,
                record,
                |rows| exec_set(graph, rows, items, params),
                &mut metrics_tick,
            )?,
            Clause::Remove { items } => write_and_defer(
                stream,
                record,
                |rows| exec_remove(graph, rows, items, params),
                &mut metrics_tick,
            )?,
            Clause::Unwind { expression, alias } => {
                let feed = unwind_feed(
                    ctx,
                    &clauses[i + 1..],
                    stream.drain()?,
                    expression,
                    alias,
                    record.is_some(),
                );
                if projection_follows(clauses.get(i + 1)) {
                    park_and_defer(feed, record, &mut metrics_tick)
                } else {
                    // The expanding form: a follower that is not a projection
                    // pulls the generator's rows as it consumes them
                    // (ADR-0660's `expand` disposition) instead of holding the
                    // expansion. The stream carries the generator's facts, so
                    // the clause reports the rows it produced when the
                    // follower drains it — the tail must not record its zero
                    // probe in the meantime.
                    defer_produced(RowStream::expanding(feed, record), &mut metrics_tick)
                }
            }
            Clause::Call {
                name,
                args,
                yield_items,
                optional,
                where_clause,
            } => {
                // The CALL arm's body — the call's one resolution, the
                // parking, the materializing run and the pad's completion —
                // lives in the `procedures` directory module
                // (`procedures::exec_call_clause`, beside `resolve_call`
                // and the classification it reads; stellar round 2,
                // F-2-2). A projection follower — the same
                // `projection_follows` guard `UNWIND` and `LOAD CSV` park
                // by — keeps the call's generator instead of its rows: the
                // composed input-rows × procedure-rows product is never
                // held (ADR-0555).
                match exec_call_clause(
                    ctx,
                    stream.drain()?,
                    CallSpec {
                        name,
                        source: args,
                        yield_items,
                        optional: *optional,
                        where_clause: where_clause.as_ref(),
                    },
                    CallPipeline {
                        profiled: record.is_some(),
                        parks: projection_follows(clauses.get(i + 1)),
                        terminal: i + 1 == clauses.len(),
                    },
                    || star_scope_names(&clauses[..i]),
                )? {
                    CallClauseOut::Ran {
                        rows: call_rows,
                        result: call_result,
                    } => {
                        last_result = call_result.or(last_result);
                        RowStream::held(call_rows)
                    }
                    CallClauseOut::Parked(feed) => park_and_defer(feed, record, &mut metrics_tick),
                }
            }
            Clause::With { .. } => {
                let spec = ProjectionFields::of_projection(clause)?;
                if streams_mapping_with(rows_from, folded.is_some(), &stream, &spec) {
                    defer_produced(
                        stream_with(ctx, stream, &spec, scope.as_ref(), record)?,
                        &mut metrics_tick,
                    )
                } else {
                    let mut rows = project_clause(
                        ctx,
                        stream,
                        &mut folded,
                        &spec,
                        false,
                        rows_from,
                        scope.as_ref(),
                        &mut metrics_tick,
                    )?;
                    if let Some(scope) = scope.as_ref().filter(|s| !s.is_empty()) {
                        carry_scope_bindings(&mut rows, scope.bindings());
                    }
                    RowStream::held(rows)
                }
            }
            Clause::Return { items, .. } => {
                let spec = ProjectionFields::of_projection(clause)?;
                let streamed_to = match &mut terminal {
                    Terminal::Stream(sink)
                        if folded.is_none() && !matches!(rows_from, RowSource::SinkLanded(_)) =>
                    {
                        Some(&mut **sink)
                    }
                    _ => None,
                };
                if let Some(sink) = streamed_to {
                    last_result = Some(stream_terminal_return(
                        ctx,
                        stream,
                        sink,
                        &TerminalProjection {
                            class: classed(graph, &spec, scope.as_ref())?,
                            scope: scope.as_ref(),
                            clauses,
                        },
                        rows_from,
                    )?);
                    RowStream::held(Vec::new())
                } else {
                    let mut rows = project_clause(
                        ctx,
                        stream,
                        &mut folded,
                        &spec,
                        true,
                        rows_from,
                        scope.as_ref(),
                        &mut metrics_tick,
                    )?;
                    if let Some(tick) = metrics_tick.take() {
                        tick.record(i, &rows, clause_ladder);
                    }
                    last_result = Some(return_result(
                        graph,
                        items,
                        clauses,
                        &mut rows,
                        scope.as_ref(),
                    )?);
                    RowStream::held(rows)
                }
            }
        };
        // The loop's one scope bookkeeping: every clause the dispatch just
        // consumed (`i` plus whatever a MATCH fast path swallowed past it)
        // advances the working scope past its `WITH` boundaries — the
        // in-arm advances and the fast path's replay are this one tail, and
        // the advance itself is the one operation that recomputes the
        // exclusion and re-publishes the graph's active value frame.
        if let Some(scope) = scope.as_mut() {
            for consumed in &clauses[i..=i + skip] {
                if let Clause::With { items, .. } = consumed {
                    scope.advance_for_with(graph, items);
                }
            }
        }
        // ADR-0344 phase 2 + metric fields + ADR-0463: report one clause
        // operator's metrics — rows produced, store accesses and their read
        // kinds, phase times, expression bytes, row-materialization bytes,
        // elapsed — to the PROFILE sink its tick carries, at the shared
        // clause-exit tail of the dispatch loop. The tick is `None` exactly
        // when no sink is attached (the off-path branch), so the elapsed
        // read, the counter reads, and the row-size walk happen only on the
        // PROFILE path.
        if let Some(tick) = metrics_tick {
            tick.record(i, stream.probe(), clause_ladder);
        }
        clause_i = i + 1 + skip;
    }
    Ok((stream.drain()?, last_result))
}

/// Run one `WITH`/`RETURN` projection over the clause loop's one input —
/// the stream slot, or the `MATCH`-folded aggregation — and close a fused
/// generator it drained. The projection's other input, the `MATCH`-folded
/// aggregation, is the one value that is not a row stream; it is never
/// present beside a non-empty stream.
#[allow(clippy::too_many_arguments)]
fn project_clause<'a>(
    ctx: ExecCtx<'a>,
    stream: RowStream<'a>,
    folded: &mut Option<Aggregation<'a>>,
    spec: &ProjectionFields<'a>,
    inflate: bool,
    rows_from: RowSource,
    scope: Option<&ExecScope>,
    tick: &mut Option<ProfileTick<'a>>,
) -> Result<Vec<Row>> {
    let facts = stream.facts();
    let input = match folded.take() {
        Some(aggregation) => {
            if !stream.is_empty_held() {
                return Err(Error::internal("a folded MATCH met a non-empty feed"));
            }
            ProjectionInput::Feed(RowFeed::Folded(Box::new(aggregation)))
        }
        None => match rows_from {
            RowSource::SinkProjected => ProjectionInput::SinkProjected(stream.into_held()?),
            RowSource::SinkLanded(tail) => {
                ProjectionInput::SinkLanded(tail.into_landed(stream.into_held()?))
            }
            RowSource::Bindings => ProjectionInput::Feed(RowFeed::Held(stream)),
        },
    };
    let rows = project_rows(ctx, input, spec, inflate, scope)?;
    finish_parked_feed(facts, tick.as_mut());
    Ok(rows)
}
