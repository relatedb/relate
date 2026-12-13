//! The `MATCH` clause arm of the clause dispatcher: the `SEARCH` path, the
//! folded-`MATCH` fast paths, and the operator ladder with its consumers.
//! `dispatch.rs` owns the loop; this owns what one `MATCH` clause does and
//! hands the loop back one [`MatchArm`] for its loop-carried state.

use std::collections::HashSet;
use std::ops::ControlFlow;

use relate_core::Result;
use relate_ir::Clause;
use relate_planner::MatchStrategy;

use crate::ctx::ExecCtx;
use crate::eval::rows_logical_bytes;
use crate::metrics::{ParkedRecord, PlanMetricsSite};
use crate::overlay::ExecGraph;
use crate::row::Row;

use super::agg_fold::FoldedResult;
use super::aggregate::Aggregation;
use super::ladder_facts::{LadderFacts, MatchClauseInputs, MatchOperator};
use super::match_chain::{open_match_consumer, ClassSlots, Landing, LandingKind, MatchConsumer};
use super::match_clause::{charge_finished_container, run_match_operator_ladder, LadderRun};
use super::match_folds::try_match_folds;
use super::pattern_policies::{MatchReduce, ReduceSink};
use super::profile_tick::{record_fused_clauses, StreamedClause};
use super::project::RowSource;
use super::pushdown::{live_from, match_limit_cap, trim_rows};
use super::scope::Scope;
use super::search::search_match_clause;
use super::sink::sinkable_projection;
use super::{QueryResult, StageDelta};

/// What one `MATCH` clause leaves the dispatch loop: its output rows and the
/// loop-carried facts the clause decided.
pub(super) struct MatchArm<'a> {
    pub(super) rows: Vec<Row>,
    /// The part's result when a fold answered the `MATCH` outright.
    pub(super) last_result: Option<QueryResult>,
    /// Extra clauses past this one the arm consumed (0 for the ordinary
    /// one-clause advance).
    pub(super) skip: usize,
    /// The operator ladder's facts (LABS-1117, LABS-1437); `None` when no
    /// `MATCH` operator ran (a fold answered it).
    pub(super) ladder: Option<LadderFacts>,
    /// The aggregation a streamed `MATCH` fed, waiting for its consumer.
    pub(super) folded: Option<Aggregation<'a>>,
    /// Whether the rows already carry the next projection's columns.
    pub(super) rows_source: RowSource,
    /// The whole fact a streamed consumer took as rows were emitted — the
    /// rows that flowed through and the bytes this clause is accountable
    /// for holding — the fact the dispatcher's tick reads when its own
    /// output rows hold only what the run left behind.
    pub(super) streamed: Option<StreamedClause>,
}

/// Run the `MATCH` at `clauses[i]`. A consumer that can take the rows as
/// they are emitted (the following aggregation, or the run of stages
/// `match_chain.rs`) streams them — PROFILE included: `profile`, the
/// statement's PROFILE site when one is attached, rides the run so every
/// consumed stage records its own facts, and the tick observes the head
/// clause through [`MatchArm::streamed`] instead of the clause holding
/// its output for attribution.
pub(super) fn exec_match_arm<'a>(
    ctx: ExecCtx<'a>,
    mut rows: Vec<Row>,
    clauses: &'a [Clause],
    i: usize,
    slots: &'a ClassSlots<'a>,
    scope: Scope<'_>,
    profile: Option<PlanMetricsSite<'a>>,
) -> Result<MatchArm<'a>> {
    let value_scope = ctx.value_scope();
    let planned_strategy = ctx.strategy(i);
    let ExecCtx { graph, params, .. } = ctx;
    let Clause::Match {
        optional,
        match_mode,
        patterns,
        where_clause,
        search,
        using_index: _,
        using_join: _,
    } = &clauses[i]
    else {
        unreachable!("exec_match_arm is dispatched on a MATCH clause")
    };
    let (optional, match_mode) = (*optional, *match_mode);
    // Pre-dispatch static and parameter-only pattern validation (51N23
    // self-endpoint shortest-path rejection and selector count parameter
    // validation) — per entering row, matching `dispatch::zero_row`'s one
    // validation entry point.
    if !rows.is_empty() {
        super::validate_match_patterns(patterns, params)?;
        // ADR-0895: the filters that start when an outer row enters.
        super::closed_conjuncts::check_entering_row_closed_conjuncts(ctx, &clauses[i], i)?;
    }
    let mut out = MatchArm {
        rows: Vec::new(),
        last_result: None,
        skip: 0,
        ladder: None,
        folded: None,
        rows_source: RowSource::Bindings,
        streamed: None,
    };
    if let Some(search) = search {
        // The SEARCH walk takes the same consumer as the ladder's
        // `MATCH`: a following aggregation (or a run of stages) folds
        // each matched row as it is produced, so the clause's whole
        // output is never held (ADR-0555, ADR-0660's `expand`
        // disposition). An `OPTIONAL` SEARCH keeps the held path: its
        // null row is the input row, which the consumer's landing does
        // not carry.
        let consumer = if optional {
            None
        } else {
            open_match_consumer(
                ctx.at_clause_offset(i),
                &clauses[i..],
                slots,
                i,
                scope,
                profile.map(|site| ParkedRecord::at(site, i)),
            )?
        };
        rows = search_match_clause(
            ctx,
            rows,
            MatchClauseInputs {
                optional,
                match_mode,
                patterns,
                where_clause: where_clause.as_ref(),
            },
            search,
            consumer.as_ref().map(MatchConsumer::as_fold),
        )?;
        // A SEARCH MATCH resolves its candidate window from
        // the vector index and then walks the pattern with the
        // per-row `match_clause` directly (`exec/search.rs`),
        // never the ladder — its rung is the walker (LABS-1117).
        out.ladder = Some(LadderFacts::walker());
        if let Some(consumer) = consumer {
            let (
                observed,
                Landing {
                    offered,
                    consumed,
                    kind,
                },
            ) = consumer.finish(graph)?;
            out.skip = consumed;
            out.streamed = Some(StreamedClause {
                rows: Some(offered),
                downstream: observed.unwrap_or_default(),
            });
            match kind {
                LandingKind::Folded(aggregation) => out.folded = Some(*aggregation),
                LandingKind::Rows {
                    rows: landed,
                    source,
                } => {
                    rows = landed;
                    out.rows_source = source;
                }
            }
        } else {
            if let Some(live) = live_from(&clauses[i + 1..]) {
                trim_rows(graph, &mut rows, &live);
            }
            // The same ADR-0463 (LABS-781) MATCH-container charge
            // as the ladder landing below, through the one bulk
            // spelling — the SEARCH arm's own ownership statement:
            // it reports the walker's rung, but its walker runs
            // are per-candidate, so the clause-level container is
            // only whole — and only chargeable — here, and this
            // arm charges it itself rather than arriving charged.
            charge_finished_container(graph, &rows)?;
        }
    } else {
        // Zero-`Row` direct projection for 0-hop `[MATCH, RETURN]` under
        // PROFILE (non-PROFILE runs the identical operator in
        // `dispatch::run_clauses_mode` ahead of the clause loop).
        if !optional && profile.is_some() && i == 0 && clauses.len() == 2 {
            if let Some(direct) = super::batch_project::try_zero_hop_direct_return_profiled(
                ctx,
                &clauses[i..],
                &rows,
            )? {
                out.last_result = Some(direct.result);
                out.skip = 1;
                out.ladder = Some(LadderFacts {
                    operator: MatchOperator::BatchChain,
                    frontier_decline: None,
                });
                out.streamed = Some(StreamedClause {
                    rows: Some(direct.matched_rows),
                    downstream: StageDelta::default(),
                });
                if let Some(site) = profile {
                    record_fused_clauses(
                        site,
                        i + 1,
                        i + 1,
                        Some(direct.returned_rows),
                        direct.returned_bytes,
                    );
                }
                return Ok(out);
            }
        }
        // ADR-0749: when the planner selected WcojIntersect, try its zero-row
        // counting fold first; if declined (non-count RETURN, grouped agg, LIMIT),
        // skip the single-pattern aggregate folds so execution enters
        // `try_wcoj_intersect` in the operator ladder directly.
        let wcoj_planned = planned_strategy == Some(MatchStrategy::WcojIntersect)
            && !super::join::intersect::wcoj_disabled();
        let wcoj_folded = if !optional && wcoj_planned {
            super::join::wcoj_entry::try_fold_wcoj_count(
                ctx.at_clause_offset(i),
                &rows,
                &clauses[i..],
                scope,
            )?
        } else {
            None
        };
        // ADR-0737: when the planner selected HashJoinCrossClause, skip the
        // aggregate-fold shortcuts (such as morsel_agg) so execution enters
        // try_cross_clause_hash_join directly. Do NOT skip `try_match_folds`
        // for WcojIntersect when `try_fold_wcoj_count` declined: existence
        // folds like `COUNT(DISTINCT c.ID) > 0` short-circuit on the first
        // match in O(1), whereas full WCOJ enumeration would walk the whole graph.
        let skip_folds_for_join =
            planned_strategy == Some(MatchStrategy::HashJoinCrossClause) && !hash_join_disabled();
        let folded = if let Some(folded) = wcoj_folded {
            Some((folded, None))
        } else if !optional && !skip_folds_for_join {
            try_match_folds(graph, &rows, &clauses[i..], params, value_scope)?
        } else {
            None
        };
        match folded {
            Some((folded, rung)) => {
                rows = folded.rows;
                let returned_row_count = match &folded.result {
                    FoldedResult::Returned(result) => Some(result.rows.len() as u64),
                    FoldedResult::IntermediateWith => None,
                };
                match folded.result {
                    FoldedResult::Returned(result) => {
                        out.last_result = Some(result);
                    }
                    FoldedResult::IntermediateWith => {
                        scope.carry_into(&mut rows);
                    }
                }
                out.skip = folded.consumed_after;
                let operator = rung.map(MatchOperator::Rung).or(folded.operator);
                if let Some(operator) = operator {
                    out.ladder = Some(LadderFacts {
                        operator,
                        frontier_decline: None,
                    });
                }
                if folded.consumed_after > 0 {
                    let row_count = returned_row_count.unwrap_or(rows.len() as u64);
                    // The fold never materialized intermediate MATCH rows:
                    // only the terminal folded clause retains the output rows.
                    // The MATCH itself streamed what the fold counted, when
                    // the fold knows it (#1580), not the folded row count.
                    out.streamed = Some(StreamedClause {
                        rows: folded.matched_rows,
                        downstream: StageDelta::default(),
                    });
                    if let Some(site) = profile {
                        record_fused_clauses(
                            site,
                            i + 1,
                            i + folded.consumed_after,
                            Some(row_count),
                            rows_logical_bytes(&rows),
                        );
                    }
                }
            }
            None => {
                // Multi-MATCH WCOJ fusion (k >= 2 consecutive plain MATCH
                // clauses): when the planner selected WcojIntersect and the
                // counting fold declined (non-count RETURN, grouped agg,
                // OPTIONAL MATCH, WITH, LIMIT), stream the fused run directly
                // into the downstream cap/consumer/projection at `i + k - 1`.
                // If declined at runtime (e.g. `rows.len() != 1`), fall back
                // cleanly to the single-clause operator ladder below.
                if !optional && wcoj_planned {
                    if let Some(fused_arm) =
                        try_fused_wcoj_arm(ctx, &rows, clauses, i, slots, scope, profile)?
                    {
                        return Ok(fused_arm);
                    }
                }
                // The MATCH's own WHERE no longer disarms the
                // plain LIMIT pull-in (LABS-853):
                // `match_limit_cap` states the WHERE policy,
                // and `match_clause` filters in the sink ahead
                // of the count.
                let MatchTailPlan {
                    cap,
                    consumer,
                    projection,
                } = open_match_tail(
                    ctx,
                    clauses,
                    i,
                    optional,
                    patterns,
                    where_clause.as_ref(),
                    rows.len(),
                    slots,
                    scope,
                    profile,
                )?;
                // The operator ladder — batch chain
                // (ADR-0468), contracted kernel (ADR-0473),
                // per-row walker, first taker owns the clause
                // — lives in `match_clause.rs`, one place with
                // one admission gate.
                let LadderRun {
                    rows: ladder_rows,
                    facts,
                } = run_match_operator_ladder(
                    ctx,
                    rows,
                    MatchClauseInputs {
                        optional,
                        match_mode,
                        patterns,
                        where_clause: where_clause.as_ref(),
                    },
                    cap,
                    projection.as_ref(),
                    &clauses[i + 1..],
                    consumer.as_ref().map(MatchConsumer::as_fold),
                    planned_strategy,
                    None,
                )?;
                rows = ladder_rows;
                let streamed = consumer.is_some();
                // The ladder's one returned value; the tick
                // projects both PROFILE facts from it below.
                out.ladder = Some(facts);
                finish_match_landing(
                    graph,
                    &mut out,
                    &mut rows,
                    consumer,
                    projection.is_some(),
                    &clauses[i + 1..],
                    0,
                )?;
                // ADR-0463 (LABS-781,
                // OPLANE_REQ-00345609): the MATCH output
                // container is a retaining container. The
                // operators that charge at their own
                // emission points (the walker, the frontier
                // row rung) arrive charged; the rest hand
                // this layer a finished container, whose
                // rows charge here — the one ownership
                // predicate decides which, never an
                // exclusion list re-derived from operator
                // identity. The refusal fires at ~the cap
                // with the crossing row's honest figure.
                if !streamed && facts.operator.hands_dispatch_a_finished_container() {
                    charge_finished_container(graph, &rows)?;
                }
            }
        }
    }
    out.rows = rows;
    Ok(out)
}

/// Tail-consumer and projection setup shared between single-clause and fused
/// multi-`MATCH` arms.
struct MatchTailPlan<'a> {
    cap: Option<super::pushdown::MatchCap<'a>>,
    consumer: Option<MatchConsumer<'a>>,
    projection: Option<super::sink::SinkProjection<'a>>,
}

#[allow(clippy::too_many_arguments)]
fn open_match_tail<'a>(
    ctx: ExecCtx<'a>,
    clauses: &'a [Clause],
    last_idx: usize,
    optional: bool,
    patterns: &'a [relate_ir::PathPattern],
    where_clause: Option<&'a relate_ir::Expr>,
    entering_len: usize,
    slots: &'a ClassSlots<'a>,
    scope: Scope<'_>,
    profile: Option<PlanMetricsSite<'a>>,
) -> Result<MatchTailPlan<'a>> {
    let ExecCtx { graph, params, .. } = ctx;
    let tail_clauses = &clauses[last_idx + 1..];
    let cap = if optional {
        None
    } else {
        match_limit_cap(
            tail_clauses,
            patterns,
            where_clause,
            graph,
            params,
            entering_len,
        )?
    };
    let consumer = if cap.is_none() {
        open_match_consumer(
            ctx.at_clause_offset(last_idx),
            &clauses[last_idx..],
            slots,
            last_idx,
            scope,
            profile.map(|site| ParkedRecord::at(site, last_idx)),
        )?
    } else {
        None
    };
    let projection = if consumer.is_none() {
        clauses
            .get(last_idx + 1)
            .and_then(|next| sinkable_projection(graph, next))
    } else {
        None
    };
    Ok(MatchTailPlan {
        cap,
        consumer,
        projection,
    })
}

/// Shared landing policy for both single-clause (`skip_base == 0`) and fused
/// multi-`MATCH` (`skip_base == k - 1`) arms: finishes any downstream consumer,
/// records `out.skip` / `out.streamed` / `out.folded` / `out.rows_source`, or
/// trims live columns when unstreamed.
fn finish_match_landing<'a>(
    graph: &ExecGraph<'_>,
    out: &mut MatchArm<'a>,
    rows: &mut Vec<Row>,
    consumer: Option<MatchConsumer<'a>>,
    has_projection: bool,
    tail_clauses: &[Clause],
    skip_base: usize,
) -> Result<()> {
    if let Some(consumer) = consumer {
        let (
            observed,
            Landing {
                offered,
                consumed,
                kind,
            },
        ) = consumer.finish(graph)?;
        out.skip = skip_base + consumed;
        out.streamed = Some(StreamedClause {
            rows: Some(offered),
            // No chain evidence — a directly fed fold — is the
            // default delta: nothing to subtract.
            downstream: observed.unwrap_or_default(),
        });
        match kind {
            LandingKind::Folded(aggregation) => {
                out.folded = Some(*aggregation);
            }
            LandingKind::Rows {
                rows: landed,
                source,
            } => {
                *rows = landed;
                out.rows_source = source;
            }
        }
    } else if has_projection {
        out.rows_source = RowSource::SinkProjected;
    } else if let Some(live) = live_from(tail_clauses) {
        // A sink projection already dropped the bindings the next clause
        // does not name. Trimming here would keep the pre-projection
        // variables and discard the output columns.
        trim_rows(graph, rows, &live);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn try_fused_wcoj_arm<'a>(
    ctx: ExecCtx<'a>,
    rows: &[Row],
    clauses: &'a [Clause],
    i: usize,
    slots: &'a ClassSlots<'a>,
    scope: Scope<'_>,
    profile: Option<PlanMetricsSite<'a>>,
) -> Result<Option<MatchArm<'a>>> {
    let [entering] = rows else {
        return Ok(None);
    };
    let ExecCtx { graph, params, .. } = ctx;
    let bound: HashSet<String> = entering.iter().map(|(k, _)| k.to_string()).collect();
    let Some((run, plan)) = super::join::wcoj_entry::resolve_fused_wcoj(ctx, clauses, i, &bound)
    else {
        return Ok(None);
    };
    let k = run.clause_count;
    if k < 2 {
        return Ok(None);
    }

    let last_idx = i + k - 1;
    // Stand down when the tail is a boolean-count existence probe
    // (`count(DISTINCT x) > 0` / `>= 1`) so the streaming chain +
    // `try_fold_boolean_count` short-circuits on the first hit in `O(1)`
    // instead of enumerating the full fused WCOJ.
    if super::exists_probe::is_boolean_count_span(&clauses[last_idx..], params) {
        return Ok(None);
    }
    let tail_clauses = &clauses[i + k..];
    let MatchTailPlan {
        mut cap,
        consumer,
        projection,
    } = open_match_tail(
        ctx,
        clauses,
        last_idx,
        false,
        &[],
        run.where_clauses.first().copied(),
        rows.len(),
        slots,
        scope,
        profile,
    )?;
    let fold = consumer.as_ref().map(MatchConsumer::as_fold);
    let reduce = (projection.is_some() || fold.is_some()).then_some(MatchReduce {
        sink: ReduceSink::select(projection.as_ref(), fold),
        patterns: &[],
        where_clause: None,
        params,
        single_input: true,
    });

    let mut out_rows = Vec::new();
    let mut charge = graph.retain_bytes(0)?;
    let engaged = super::join::wcoj_entry::try_wcoj_intersect_fused(
        ctx,
        rows,
        &run,
        &plan,
        cap.as_mut(),
        reduce.as_ref(),
        |finished| {
            charge.add_row(graph, finished.values())?;
            out_rows.push(finished);
            Ok(ControlFlow::Continue(()))
        },
    )?;
    if !engaged {
        return Ok(None);
    }

    let mut out = MatchArm {
        rows: Vec::new(),
        last_result: None,
        skip: k - 1,
        ladder: Some(LadderFacts::walker()),
        folded: None,
        rows_source: RowSource::Bindings,
        streamed: None,
    };
    finish_match_landing(
        graph,
        &mut out,
        &mut out_rows,
        consumer,
        projection.is_some(),
        tail_clauses,
        k - 1,
    )?;
    // Clauses `i + 1 ..= last_idx` ran fused inside the head clause's WCOJ
    // traversal: record their PROFILE metrics beside any downstream chain
    // stages that `finish_match_landing` already reported.
    let (fused_rows, fused_memory_bytes) = match out.streamed {
        Some(StreamedClause { rows, .. }) => (rows, 0),
        None => {
            let row_count = out_rows.len() as u64;
            out.streamed = Some(StreamedClause {
                rows: Some(row_count),
                downstream: StageDelta::default(),
            });
            let mem = if profile.is_some() {
                rows_logical_bytes(&out_rows)
            } else {
                0
            };
            (Some(row_count), mem)
        }
    };
    if let Some(site) = profile {
        record_fused_clauses(site, i + 1, last_idx, fused_rows, fused_memory_bytes);
    }
    out.rows = out_rows;
    Ok(Some(out))
}

pub(super) fn hash_join_disabled() -> bool {
    #[cfg(test)]
    {
        super::join::HASH_JOIN_DISABLED.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        false
    }
}
