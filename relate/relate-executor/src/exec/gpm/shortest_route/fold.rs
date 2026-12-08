//! Consumer-aware `MATCH`-plus-`RETURN` fold for shortest-path patterns.
//!
//! Pushes `count(*)`, `length(p)`, `min/max/sum/avg(length(p))`, grouped
//! shortest-path aggregates (`RETURN length(p), count(*)`, `RETURN a.name,
//! count(*)`), and length-only projections (`RETURN length(p)`,
//! `RETURN a.name, b.name, length(p)`) directly into the trail-free shortest-
//! path driver ([`super::counted::run_counted_route`]). No `Vec<RelId>` trail
//! or `Value::Path` is ever constructed.

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};

use relate_core::tokens::WorkspaceCharge;
use relate_core::{Result, Value};
use relate_ir::{
    classify_aggregate, AggregateKind, BinaryOp, Clause, Expr, MatchMode, PathPattern,
    PatternElement, Projection,
};
use relate_names::SmallName;

use crate::ctx::ExecCtx;
use crate::distinct_set::DistinctSet;
use crate::eval::{eval, expr_vars, extreme_offer, is_agg_expr, Extreme};
use crate::exec::agg_fold::{
    finish_already_paged, finish_folded_rows, fold_plain_return, fold_return, project_ranked_row,
    FoldOutput, FoldedReturn, Rank,
};
use crate::exec::gpm::GpmFilters;
use crate::exec::match_folds::FoldCtx;
use crate::exec::one_path::{match_one_path, PathFilters};
use crate::exec::pattern_policies::MatchTail;
use crate::exec::pushdown::{flatten_and_owned, match_scope, Residual};
use crate::group_key::GroupKey;
use crate::row::Row;
use crate::shortest::reject_static_common_end_nodes;
use crate::workspace::map_entries_bytes;
use crate::UsedSet;

use super::counted::{counted_enabled, run_counted_route, CountedOutcome};
use super::guard::{route_shape, Spelling};
use super::route::Route;
use super::RouteCaches;

/// Synthetic variable name bound to the shortest-path depth (`i64`) while
/// evaluating rewritten `length(p)` expressions.
pub(super) const SYNTH_LEN_VAR: &str = "__relate_shortest_len";

/// Estimated retained bytes per emitted non-aggregate projected row for
/// workspace budgeting (ADR-0463).
const ROW_BYTES: u64 = 128;

/// Fold rung entry for `match_folds.rs`: answers a `MATCH` ending in a
/// shortest-path pattern paired with a `RETURN` that only observes counts,
/// `length(p)`, and/or endpoint/entering-row expressions.
pub(crate) fn try_fold_shortest_return(ctx: &FoldCtx<'_>) -> Result<Option<FoldedReturn>> {
    if !counted_enabled() {
        return Ok(None);
    }
    let Some(Clause::Match {
        optional: false,
        match_mode: MatchMode::DifferentRelationships,
        patterns,
        where_clause,
        search: None,
        ..
    }) = ctx.clauses.first()
    else {
        return Ok(None);
    };
    let Some(shortest_idx) = patterns.iter().position(|p| p.selector.is_some()) else {
        return super::cross_clause_fan::try_fold_cross_clause_shortest_return(ctx);
    };
    let path = &patterns[shortest_idx];
    if patterns
        .iter()
        .enumerate()
        .any(|(i, p)| i != shortest_idx && !is_plain_single_node_pattern(p))
    {
        return Ok(None);
    }
    let Some(plan) = ReturnPlan::compile(ctx.tail, ctx.params, path) else {
        return Ok(None);
    };
    let conjuncts = where_clause
        .as_ref()
        .map(flatten_and_owned)
        .unwrap_or_default();
    let gpm_filters = GpmFilters::resolve(ctx.graph, path);
    let caches = RouteCaches::default();
    let exec_ctx = ExecCtx::new(ctx.graph, ctx.params);

    // Empty entering-row fast path (also exercised by `fold_would_take`).
    // Only claim mid-pipeline clauses in `fold_would_take` for all-path
    // selectors (`allShortestPaths` / `ALL SHORTEST` / `SHORTEST 1 GROUP`),
    // where enumerating trails can be exponential; single-path and counted
    // selectors keep streaming through `match_chain` so upstream Cartesian
    // products stay bounded in memory (ADR-0555). Top-level `MATCH` clauses
    // enter with 1 empty row and always take the fold below.
    if ctx.rows.is_empty() {
        let probe = Row::new();
        let scope = match_scope(ctx.graph, &probe, patterns);
        let residual = Residual {
            conjuncts: &conjuncts,
            scope: &scope,
        };
        let halt = Cell::new(false);
        let Some(shape) = route_shape(
            path,
            &gpm_filters,
            MatchMode::DifferentRelationships,
            &UsedSet::default(),
            &probe,
            ctx.params,
            Spelling::of(path),
        ) else {
            return Ok(None);
        };
        if !shape.selection.all() {
            return Ok(None);
        }
        let Some(route) =
            Route::try_new_with(exec_ctx, path, &probe, shape, &residual, &halt, &caches)
        else {
            return Ok(None);
        };
        if route.filters.path.is_some() || route.filters.has_keyword_path_residual {
            return Ok(None);
        }
        return plan.finish_empty(ctx.graph).map(Some);
    }

    // 51N23 static check on non-empty entering rows (mirrors `match_gpm_path`).
    reject_static_common_end_nodes(path)?;

    let (driving_rows, _prefix_charge) =
        expand_single_nodes(exec_ctx, ctx.rows, patterns, shortest_idx, &conjuncts)?;
    drive_counted_fold(
        exec_ctx,
        &plan,
        path,
        &gpm_filters,
        &caches,
        driving_rows.as_ref(),
        patterns,
        &conjuncts,
    )
}

/// Shared offer-driving adapter for single-clause (`fold.rs`) and cross-clause
/// (`cross_clause_fan.rs`) trail-free shortest-path folds.
#[allow(clippy::too_many_arguments)]
pub(super) fn drive_counted_fold(
    exec_ctx: ExecCtx<'_>,
    plan: &ReturnPlan<'_>,
    path: &PathPattern,
    gpm_filters: &GpmFilters,
    caches: &RouteCaches,
    driving_rows: &[Row],
    scope_patterns: &[PathPattern],
    conjuncts: &[Expr],
) -> Result<Option<FoldedReturn>> {
    let mut state = plan.init_state(exec_ctx.graph)?;
    let mut declined = false;
    let mut stopped = false;
    let synth = SmallName::from_name(SYNTH_LEN_VAR);

    for row in driving_rows {
        if stopped {
            break;
        }
        let scope = match_scope(exec_ctx.graph, row, scope_patterns);
        let residual = Residual {
            conjuncts,
            scope: &scope,
        };
        let outcome = run_counted_route(
            exec_ctx,
            path,
            gpm_filters,
            caches,
            row,
            &UsedSet::default(),
            MatchMode::DifferentRelationships,
            &residual,
            &mut |erow, depth, count| match state
                .offer(exec_ctx, plan, erow, &synth, depth, count)?
            {
                OfferOutcome::Continue => Ok(false),
                OfferOutcome::Stop => {
                    stopped = true;
                    Ok(true)
                }
                OfferOutcome::Decline => {
                    declined = true;
                    Ok(true)
                }
            },
        )?;
        if declined || outcome == CountedOutcome::Declined {
            return Ok(None);
        }
    }

    state.finish_return(exec_ctx.graph, plan)
}

pub(super) fn is_plain_single_node_pattern(pat: &PathPattern) -> bool {
    pat.elements.len() == 1
        && matches!(pat.elements[0], PatternElement::Node(_))
        && pat.rels.is_empty()
        && pat.selector.is_none()
        && !pat.has_path_name()
        && pat.where_clause.is_none()
}

/// Expand all sibling single-node patterns (0 relationships, so `used` stays
/// empty) before running the shortest-path pattern at `shortest_idx`.
/// Returns the workspace charge alongside the expanded buffer so the caller
/// keeps the charge live for the buffer's entire lifetime (ADR-0463).
fn expand_single_nodes<'a>(
    ctx: ExecCtx<'_>,
    entering: &'a [Row],
    all_patterns: &[PathPattern],
    shortest_idx: usize,
    conjuncts: &[Expr],
) -> Result<(Cow<'a, [Row]>, WorkspaceCharge)> {
    if all_patterns.len() <= 1 {
        return Ok((Cow::Borrowed(entering), WorkspaceCharge::empty()));
    }
    let mut current: Vec<Row> = entering.to_vec();
    let mut charge = WorkspaceCharge::empty();
    for (idx, pat) in all_patterns.iter().enumerate() {
        if idx == shortest_idx {
            continue;
        }
        let filters = PathFilters::resolve(ctx.graph, pat, MatchMode::DifferentRelationships);
        let mut next = Vec::new();
        for row in current {
            let scope = match_scope(ctx.graph, &row, all_patterns);
            let residual = Residual {
                conjuncts,
                scope: &scope,
            };
            let matched = match_one_path(
                ctx,
                pat,
                &filters,
                row,
                UsedSet::default(),
                MatchMode::DifferentRelationships,
                &residual,
                None,
                MatchTail::Finish { reduce: None },
            )?;
            for (r, _) in matched {
                next.push(r);
            }
            charge.resize_with(|| (next.len() as u64).saturating_mul(ROW_BYTES))?;
        }
        current = next;
        if current.is_empty() {
            break;
        }
    }
    charge.resize_with(|| (current.len() as u64).saturating_mul(ROW_BYTES))?;
    Ok((Cow::Owned(current), charge))
}

/// Compiled `RETURN` consumer plan over rewritten expressions.
pub(super) struct ReturnPlan<'a> {
    output: FoldOutput<'a>,
    kind: PlanKind,
}

enum PlanKind {
    Aggregate {
        keys: Vec<Expr>,
        aggs: Vec<ShortAggSpec>,
        ranks: Vec<Rank>,
    },
    Plain {
        exprs: Vec<Expr>,
    },
}

enum ShortAggSpec {
    CountAlways,
    CountNonNull(Expr),
    CountDistinct(Expr),
    Extreme(Extreme, Expr),
    Sum(Expr),
    Avg(Expr),
}

impl<'a> ReturnPlan<'a> {
    pub(super) fn compile(
        tail: &'a [Clause],
        params: &'a std::collections::BTreeMap<String, Value>,
        path: &PathPattern,
    ) -> Option<Self> {
        let path_names: HashSet<String> = path.path_names().map(|n| n.to_string()).collect();
        let mut forbidden: HashSet<String> = path_names.clone();
        for rel_var in path.relationship_variables() {
            forbidden.insert(rel_var.to_string());
        }
        collect_qpp_inner_vars(path, &mut forbidden);
        let synth = SmallName::from_name(SYNTH_LEN_VAR);

        if let Some(output) = fold_return(tail, params) {
            let mut keys = Vec::new();
            let mut aggs = Vec::new();
            let mut ranks = Vec::with_capacity(output.items.len());
            for item in output.items {
                if !is_agg_expr(&item.expr) {
                    let rewritten =
                        rewrite_length_expr(&item.expr, &path_names, &forbidden, &synth)?;
                    ranks.push(Rank::Key(keys.len()));
                    keys.push(rewritten);
                } else {
                    let spec = compile_agg(&item.expr, &path_names, &forbidden, &synth)?;
                    ranks.push(Rank::Agg(aggs.len()));
                    aggs.push(spec);
                }
            }
            return Some(Self {
                output,
                kind: PlanKind::Aggregate { keys, aggs, ranks },
            });
        }

        let output = fold_plain_return(tail, params)?;
        let mut exprs = Vec::with_capacity(output.items.len());
        for item in output.items {
            exprs.push(rewrite_length_expr(
                &item.expr,
                &path_names,
                &forbidden,
                &synth,
            )?);
        }
        Some(Self {
            output,
            kind: PlanKind::Plain { exprs },
        })
    }

    pub(super) fn init_state(&self, graph: &crate::overlay::ExecGraph<'_>) -> Result<FoldState> {
        Ok(match &self.kind {
            PlanKind::Aggregate { keys, aggs, .. } => {
                if keys.is_empty() {
                    FoldState::Ungrouped {
                        accs: aggs.iter().map(ShortAcc::new).collect(),
                    }
                } else {
                    FoldState::Grouped {
                        groups: HashMap::new(),
                        charge: WorkspaceCharge::empty(),
                    }
                }
            }
            PlanKind::Plain { .. } => {
                if !self.output.has_order() {
                    let bounds = self.output.page_bounds(graph)?;
                    FoldState::Plain {
                        rows: Vec::new(),
                        charge: WorkspaceCharge::empty(),
                        skip_remaining: bounds.skip as u128,
                        take_remaining: bounds.limit.map(|l| l as u128),
                        already_paged: true,
                    }
                } else {
                    FoldState::Plain {
                        rows: Vec::new(),
                        charge: WorkspaceCharge::empty(),
                        skip_remaining: 0,
                        take_remaining: None,
                        already_paged: false,
                    }
                }
            }
        })
    }

    fn finish_empty(&self, graph: &crate::overlay::ExecGraph<'_>) -> Result<FoldedReturn> {
        let rows = match &self.kind {
            PlanKind::Aggregate { keys, aggs, ranks } if keys.is_empty() => {
                let accs: Vec<ShortAcc> = aggs.iter().map(ShortAcc::new).collect();
                let vals: Vec<Value> = accs
                    .into_iter()
                    .map(|a| a.finish().expect("empty accumulator never overflows"))
                    .collect();
                vec![project_ranked_row(self.output.items, ranks, &[], |i| {
                    vals[i].clone()
                })]
            }
            _ => Vec::new(),
        };
        finish_folded_rows(graph, &self.output, rows)
    }
}

fn collect_qpp_inner_vars(path: &PathPattern, out: &mut HashSet<String>) {
    for elem in &path.elements {
        if let PatternElement::Quantified(qpp) = elem {
            if let Some(sub) = &qpp.subpath_variable {
                out.insert(sub.to_string());
            }
            for inner in &qpp.elements {
                match inner {
                    PatternElement::Node(np) => {
                        if let Some(v) = &np.variable {
                            out.insert(v.to_string());
                        }
                    }
                    PatternElement::Relationship(rp) => {
                        if let Some(v) = &rp.variable {
                            out.insert(v.to_string());
                        }
                    }
                    PatternElement::Quantified(_) => {}
                }
            }
        }
    }
}

fn compile_agg(
    expr: &Expr,
    path_names: &HashSet<String>,
    forbidden: &HashSet<String>,
    synth: &SmallName,
) -> Option<ShortAggSpec> {
    match expr {
        Expr::CountStar => Some(ShortAggSpec::CountAlways),
        Expr::Function {
            name,
            distinct,
            args,
        } => {
            let kind = name.with_str(classify_aggregate)?;
            let [arg] = args.as_slice() else {
                return None;
            };
            match kind {
                AggregateKind::Count => {
                    if !distinct {
                        if let Expr::Variable(v) = arg {
                            if v.with_str(|s| path_names.contains(s)) {
                                return Some(ShortAggSpec::CountAlways);
                            }
                        }
                    }
                    let rewritten = rewrite_length_expr(arg, path_names, forbidden, synth)?;
                    if *distinct {
                        Some(ShortAggSpec::CountDistinct(rewritten))
                    } else {
                        Some(ShortAggSpec::CountNonNull(rewritten))
                    }
                }
                AggregateKind::Min => {
                    let rewritten = rewrite_length_expr(arg, path_names, forbidden, synth)?;
                    Some(ShortAggSpec::Extreme(Extreme::Min, rewritten))
                }
                AggregateKind::Max => {
                    let rewritten = rewrite_length_expr(arg, path_names, forbidden, synth)?;
                    Some(ShortAggSpec::Extreme(Extreme::Max, rewritten))
                }
                AggregateKind::Sum if !distinct => {
                    let rewritten = rewrite_length_expr(arg, path_names, forbidden, synth)?;
                    Some(ShortAggSpec::Sum(rewritten))
                }
                AggregateKind::Avg if !distinct => {
                    let rewritten = rewrite_length_expr(arg, path_names, forbidden, synth)?;
                    Some(ShortAggSpec::Avg(rewritten))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Rewrite `length(p)`, `size(relationships(p))`, and `size(nodes(p))` into
/// `synth` (or `synth + 1`), declining (`None`) if any forbidden variable
/// (path, relationship, or QPP inner variable) is read in any other way.
fn rewrite_length_expr(
    expr: &Expr,
    path_names: &HashSet<String>,
    forbidden: &HashSet<String>,
    synth: &SmallName,
) -> Option<Expr> {
    let mut vars = HashSet::new();
    expr_vars(expr, &mut vars);
    if !vars.iter().any(|v| forbidden.contains(v)) {
        return Some(expr.clone());
    }
    match expr {
        Expr::Function {
            name,
            distinct: false,
            args,
        } if name.with_str(|s| s.eq_ignore_ascii_case("length")) => {
            if let [Expr::Variable(v)] = args.as_slice() {
                if v.with_str(|s| path_names.contains(s)) {
                    return Some(Expr::Variable(synth.clone()));
                }
            }
            None
        }
        Expr::Function {
            name,
            distinct: false,
            args,
        } if name.with_str(|s| s.eq_ignore_ascii_case("size")) => {
            if let [Expr::Function {
                name: inner,
                distinct: false,
                args: inner_args,
            }] = args.as_slice()
            {
                if let [Expr::Variable(v)] = inner_args.as_slice() {
                    if v.with_str(|s| path_names.contains(s)) {
                        if inner.with_str(|s| s.eq_ignore_ascii_case("relationships")) {
                            return Some(Expr::Variable(synth.clone()));
                        }
                        if inner.with_str(|s| s.eq_ignore_ascii_case("nodes")) {
                            return Some(Expr::Binary {
                                op: BinaryOp::Add,
                                left: Box::new(Expr::Variable(synth.clone())),
                                right: Box::new(Expr::Int(1)),
                            });
                        }
                    }
                }
            }
            None
        }
        Expr::Function {
            name,
            distinct,
            args,
        } if name.with_str(classify_aggregate).is_none() => {
            let rewritten: Option<Vec<Expr>> = args
                .iter()
                .map(|a| rewrite_length_expr(a, path_names, forbidden, synth))
                .collect();
            Some(Expr::Function {
                name: name.clone(),
                distinct: *distinct,
                args: rewritten?,
            })
        }
        Expr::Unary { op, expr: inner } => Some(Expr::Unary {
            op: *op,
            expr: Box::new(rewrite_length_expr(inner, path_names, forbidden, synth)?),
        }),
        Expr::Binary { op, left, right } => Some(Expr::Binary {
            op: *op,
            left: Box::new(rewrite_length_expr(left, path_names, forbidden, synth)?),
            right: Box::new(rewrite_length_expr(right, path_names, forbidden, synth)?),
        }),
        Expr::Case {
            when_then,
            else_expr,
        } => {
            let mut branches = Vec::with_capacity(when_then.len());
            for (w, t) in when_then {
                branches.push((
                    rewrite_length_expr(w, path_names, forbidden, synth)?,
                    rewrite_length_expr(t, path_names, forbidden, synth)?,
                ));
            }
            let else_expr = match else_expr {
                Some(e) => Some(Box::new(rewrite_length_expr(
                    e, path_names, forbidden, synth,
                )?)),
                None => None,
            };
            Some(Expr::Case {
                when_then: branches,
                else_expr,
            })
        }
        Expr::List(elems) => {
            let rewritten: Option<Vec<Expr>> = elems
                .iter()
                .map(|e| rewrite_length_expr(e, path_names, forbidden, synth))
                .collect();
            Some(Expr::List(rewritten?))
        }
        Expr::Map(entries) => {
            let mut out = Vec::with_capacity(entries.len());
            for (k, v) in entries {
                out.push((
                    k.clone(),
                    rewrite_length_expr(v, path_names, forbidden, synth)?,
                ));
            }
            Some(Expr::Map(out))
        }
        _ => None,
    }
}

pub(super) enum OfferOutcome {
    Continue,
    Stop,
    Decline,
}

pub(super) enum FoldState {
    Ungrouped {
        accs: Vec<ShortAcc>,
    },
    Grouped {
        groups: HashMap<Vec<GroupKey>, (Vec<Value>, Vec<ShortAcc>)>,
        charge: WorkspaceCharge,
    },
    Plain {
        rows: Vec<Row>,
        charge: WorkspaceCharge,
        skip_remaining: u128,
        take_remaining: Option<u128>,
        already_paged: bool,
    },
}

impl FoldState {
    pub(super) fn offer(
        &mut self,
        ctx: ExecCtx<'_>,
        plan: &ReturnPlan<'_>,
        erow: &Row,
        synth: &SmallName,
        depth: u32,
        count: u128,
    ) -> Result<OfferOutcome> {
        // Unordered plain fold with `LIMIT 0` or already-satisfied `LIMIT`:
        // stop immediately without projecting or buffering any row.
        if let FoldState::Plain {
            take_remaining: Some(0),
            ..
        } = self
        {
            return Ok(OfferOutcome::Stop);
        }
        let mut eval_row = erow.clone();
        eval_row.insert(synth.to_string(), Value::Int(i64::from(depth)));
        match (self, &plan.kind) {
            (FoldState::Ungrouped { accs }, PlanKind::Aggregate { aggs, .. }) => {
                if offer_accs(ctx, &eval_row, aggs, accs, count)? {
                    Ok(OfferOutcome::Continue)
                } else {
                    Ok(OfferOutcome::Decline)
                }
            }
            (FoldState::Grouped { groups, charge }, PlanKind::Aggregate { keys, aggs, .. }) => {
                let mut key_vals = Vec::with_capacity(keys.len());
                let mut group_key = Vec::with_capacity(keys.len());
                for kexpr in keys {
                    let v = eval(ctx.graph, &eval_row, kexpr, ctx.params)?;
                    group_key.push(GroupKey::new(&v));
                    key_vals.push(v);
                }
                let entry = groups
                    .entry(group_key)
                    .or_insert_with(|| (key_vals, aggs.iter().map(ShortAcc::new).collect()));
                let ok = offer_accs(ctx, &eval_row, aggs, &mut entry.1, count)?;
                if ok && groups.len().is_power_of_two() {
                    charge.resize_with(|| map_entries_bytes(groups.len()))?;
                }
                if ok {
                    Ok(OfferOutcome::Continue)
                } else {
                    Ok(OfferOutcome::Decline)
                }
            }
            (
                FoldState::Plain {
                    rows,
                    charge,
                    skip_remaining,
                    take_remaining,
                    ..
                },
                PlanKind::Plain { exprs },
            ) => {
                if *skip_remaining >= count {
                    *skip_remaining -= count;
                    return Ok(OfferOutcome::Continue);
                }
                let after_skip = count - *skip_remaining;
                *skip_remaining = 0;
                let emit = match take_remaining {
                    Some(rem) => {
                        let e = after_skip.min(*rem);
                        *rem -= e;
                        e
                    }
                    None => after_skip,
                };
                if emit == 0 {
                    return Ok(OfferOutcome::Stop);
                }
                let projected = project_plain_row(ctx, &eval_row, plan.output.items, exprs)?;
                for i in 0..emit {
                    ctx.graph.cancel_tick()?;
                    if i + 1 == emit {
                        rows.push(projected);
                        break;
                    }
                    rows.push(projected.clone());
                    if rows.len().is_power_of_two() {
                        charge.resize_with(|| (rows.len() as u64).saturating_mul(ROW_BYTES))?;
                    }
                }
                charge.resize_with(|| (rows.len() as u64).saturating_mul(ROW_BYTES))?;
                if *take_remaining == Some(0) {
                    Ok(OfferOutcome::Stop)
                } else {
                    Ok(OfferOutcome::Continue)
                }
            }
            _ => unreachable!("FoldState variant matches PlanKind"),
        }
    }

    pub(super) fn finish_return(
        self,
        graph: &crate::overlay::ExecGraph<'_>,
        plan: &ReturnPlan<'_>,
    ) -> Result<Option<FoldedReturn>> {
        if let FoldState::Plain {
            rows,
            already_paged: true,
            ..
        } = self
        {
            return Ok(Some(finish_already_paged(graph, &plan.output, rows)));
        }
        let rows = match (self, &plan.kind) {
            (FoldState::Ungrouped { accs }, PlanKind::Aggregate { ranks, .. }) => {
                let mut vals = Vec::with_capacity(accs.len());
                for acc in accs {
                    let Some(v) = acc.finish() else {
                        return Ok(None);
                    };
                    vals.push(v);
                }
                vec![project_ranked_row(plan.output.items, ranks, &[], |i| {
                    vals[i].clone()
                })]
            }
            (FoldState::Grouped { groups, .. }, PlanKind::Aggregate { ranks, .. }) => {
                let mut out = Vec::with_capacity(groups.len());
                for (_, (key_vals, accs)) in groups {
                    let mut vals = Vec::with_capacity(accs.len());
                    for acc in accs {
                        let Some(v) = acc.finish() else {
                            return Ok(None);
                        };
                        vals.push(v);
                    }
                    out.push(project_ranked_row(
                        plan.output.items,
                        ranks,
                        &key_vals,
                        |i| vals[i].clone(),
                    ));
                }
                out
            }
            (FoldState::Plain { rows, .. }, PlanKind::Plain { .. }) => rows,
            _ => unreachable!("FoldState variant matches PlanKind"),
        };
        Ok(Some(finish_folded_rows(graph, &plan.output, rows)?))
    }
}

fn project_plain_row(
    ctx: ExecCtx<'_>,
    eval_row: &Row,
    items: &[Projection],
    exprs: &[Expr],
) -> Result<Row> {
    let mut row = Row::new();
    for (i, (item, expr)) in items.iter().zip(exprs.iter()).enumerate() {
        let val = eval(ctx.graph, eval_row, expr, ctx.params)?;
        row.insert(item.output_name(i), val);
    }
    Ok(row)
}

fn offer_accs(
    ctx: ExecCtx<'_>,
    eval_row: &Row,
    specs: &[ShortAggSpec],
    accs: &mut [ShortAcc],
    count: u128,
) -> Result<bool> {
    for (spec, acc) in specs.iter().zip(accs.iter_mut()) {
        let ok = match spec {
            ShortAggSpec::CountAlways => acc.offer_count(count),
            ShortAggSpec::CountNonNull(expr) => {
                let val = eval(ctx.graph, eval_row, expr, ctx.params)?;
                acc.offer_non_null(&val, count)
            }
            ShortAggSpec::CountDistinct(expr) => {
                let val = eval(ctx.graph, eval_row, expr, ctx.params)?;
                acc.offer_distinct(&val)?
            }
            ShortAggSpec::Extreme(_, expr) => {
                let val = eval(ctx.graph, eval_row, expr, ctx.params)?;
                acc.offer_extreme(val);
                true
            }
            ShortAggSpec::Sum(expr) => {
                let val = eval(ctx.graph, eval_row, expr, ctx.params)?;
                acc.offer_sum(&val, count)
            }
            ShortAggSpec::Avg(expr) => {
                let val = eval(ctx.graph, eval_row, expr, ctx.params)?;
                acc.offer_avg(&val, count)
            }
        };
        if !ok {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) enum ShortAcc {
    Count(u128),
    CountDistinct(DistinctSet),
    Extreme(Extreme, Option<Value>),
    Sum {
        int_sum: i128,
        float_sum: f64,
        is_float: bool,
    },
    Avg {
        sum: f64,
        count: u128,
    },
}

impl ShortAcc {
    fn new(spec: &ShortAggSpec) -> Self {
        match spec {
            ShortAggSpec::CountAlways | ShortAggSpec::CountNonNull(_) => Self::Count(0),
            ShortAggSpec::CountDistinct(_) => Self::CountDistinct(DistinctSet::default()),
            ShortAggSpec::Extreme(kind, _) => Self::Extreme(*kind, None),
            ShortAggSpec::Sum(_) => Self::Sum {
                int_sum: 0,
                float_sum: 0.0,
                is_float: false,
            },
            ShortAggSpec::Avg(_) => Self::Avg { sum: 0.0, count: 0 },
        }
    }

    fn offer_count(&mut self, count: u128) -> bool {
        let Self::Count(total) = self else {
            unreachable!();
        };
        match total.checked_add(count) {
            Some(next) => {
                *total = next;
                true
            }
            None => false,
        }
    }

    fn offer_non_null(&mut self, val: &Value, count: u128) -> bool {
        if val.is_null() {
            return true;
        }
        self.offer_count(count)
    }

    fn offer_distinct(&mut self, val: &Value) -> Result<bool> {
        let Self::CountDistinct(set) = self else {
            unreachable!();
        };
        if !val.is_null() {
            set.insert_value(val)?;
        }
        Ok(true)
    }

    fn offer_extreme(&mut self, val: Value) {
        let Self::Extreme(kind, best) = self else {
            unreachable!();
        };
        extreme_offer(best, *kind, val, Value::order_by_cmp);
    }

    fn offer_sum(&mut self, val: &Value, count: u128) -> bool {
        let Self::Sum {
            int_sum,
            float_sum,
            is_float,
        } = self
        else {
            unreachable!();
        };
        match val {
            Value::Null => true,
            Value::Int(n) => {
                if *is_float {
                    *float_sum += (*n as f64) * (count as f64);
                    true
                } else {
                    let Ok(c) = i128::try_from(count) else {
                        return false;
                    };
                    let Some(prod) = i128::from(*n).checked_mul(c) else {
                        return false;
                    };
                    let Some(next) = int_sum.checked_add(prod) else {
                        return false;
                    };
                    *int_sum = next;
                    true
                }
            }
            Value::Float(f) => {
                if !*is_float {
                    *float_sum = *int_sum as f64;
                    *is_float = true;
                }
                *float_sum += f * (count as f64);
                true
            }
            _ => false,
        }
    }

    fn offer_avg(&mut self, val: &Value, count: u128) -> bool {
        let Self::Avg { sum, count: n } = self else {
            unreachable!();
        };
        match val {
            Value::Null => true,
            Value::Int(v) => {
                *sum += (*v as f64) * (count as f64);
                match n.checked_add(count) {
                    Some(next) => {
                        *n = next;
                        true
                    }
                    None => false,
                }
            }
            Value::Float(f) => {
                *sum += f * (count as f64);
                match n.checked_add(count) {
                    Some(next) => {
                        *n = next;
                        true
                    }
                    None => false,
                }
            }
            _ => false,
        }
    }

    fn finish(self) -> Option<Value> {
        match self {
            Self::Count(total) => i64::try_from(total).ok().map(Value::Int),
            Self::CountDistinct(set) => i64::try_from(set.len()).ok().map(Value::Int),
            Self::Extreme(_, best) => Some(best.unwrap_or(Value::Null)),
            Self::Sum {
                int_sum,
                float_sum,
                is_float,
            } => {
                if is_float {
                    Some(Value::Float(float_sum))
                } else {
                    i64::try_from(int_sum).ok().map(Value::Int)
                }
            }
            Self::Avg { sum, count } => {
                if count == 0 {
                    Some(Value::Null)
                } else {
                    Some(Value::Float(sum / (count as f64)))
                }
            }
        }
    }
}
