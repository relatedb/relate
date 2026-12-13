//! Zero-`Row` direct projection consumer on top of ADR-0468's
//! [`super::batch::ZeroHopBatchPlan`].
//!
//! For single-node 0-hop `MATCH (u:Label ...) [WHERE ...] RETURN <items> [SKIP s] [LIMIT l]`
//! queries whose `RETURN` items read only node properties (`u.prop`), node
//! identity/metadata (`id(u)`, `elementId(u)`, `labels(u)`), or scope-invariant
//! expressions, this consumer reads directly from `ExecGraph` per surviving
//! `NodeId` into `Vec<Vec<Value>>` — eliminating `bind_node_stub`,
//! `Interner::cached_labels`, `Arc<Node>`, `Row`, `RowNames`, and
//! `SinkProjection`.

use relate_core::{Error, NodeId, Result, Value};
use relate_ir::{var_prop_named, Clause, Expr, MatchMode, Projection};
use relate_names::{NamedToken, SmallName};

use crate::consumer::BatchFlow;
use crate::ctx::ExecCtx;
use crate::eval::{eval, is_agg_expr, ValueScope};
use crate::overlay::ExecGraph;
use crate::row::Row;

use super::batch::prepare_zero_hop_batch;
use super::dispatch::Terminal;
use super::order::resolve_page_bounds;
use super::pushdown::flatten_and_owned;
use super::scope::{has_star_item, return_columns};
use super::QueryResult;

/// One compiled `RETURN` item evaluated directly from a surviving `NodeId`
/// without materializing `Row` or `Arc<Node>`.
enum DirectItem<'a> {
    /// `<var>.<prop>` — resolved directly through `ExecGraph::node_prop_resolved`.
    Prop(NamedToken),
    /// `id(<var>)` — `Value::Int(id.0 as i64)`.
    Id,
    /// `elementId(<var>)` — `relate_core::node_element_id(id.0 as i64, ns)`.
    ElementId,
    /// `labels(<var>)` — `ExecGraph::node_labels(id)` as `Value::List`.
    Labels,
    /// Scope-invariant expression evaluated lazily on the first emitted row
    /// (preserving Cypher's zero-row non-evaluation semantics) and reused.
    Const {
        expr: &'a Expr,
        cached: Option<Value>,
    },
}

impl DirectItem<'_> {
    fn eval(
        &mut self,
        graph: &ExecGraph<'_>,
        seed: &Row,
        params: &std::collections::BTreeMap<String, Value>,
        id: NodeId,
    ) -> Result<Value> {
        match self {
            DirectItem::Prop(key) => Ok(graph.node_prop_resolved(id, key).unwrap_or(Value::Null)),
            DirectItem::Id => Ok(Value::Int(id)),
            DirectItem::ElementId => {
                let eid = relate_core::node_element_id(id, graph.namespace()).ok_or_else(|| {
                    Error::execution("elements of this namespace have no element ids")
                })?;
                Ok(Value::String(eid.into()))
            }
            DirectItem::Labels => {
                let labels = graph.node_labels(id).unwrap_or_default();
                Ok(Value::List(
                    labels
                        .into_iter()
                        .map(|l| Value::String(l.into()))
                        .collect::<Vec<_>>()
                        .into(),
                ))
            }
            DirectItem::Const { expr, cached } => {
                if let Some(val) = cached {
                    return Ok(val.clone());
                }
                let val = eval(graph, seed, expr, params)?;
                *cached = Some(val.clone());
                Ok(val)
            }
        }
    }
}

/// Compile one `RETURN` projection item for direct `NodeId` evaluation.
fn compile_direct_item<'a>(
    item: &'a Projection,
    var: &SmallName,
    scope: ValueScope<'_>,
) -> Option<DirectItem<'a>> {
    let expr = &item.expr;
    if is_agg_expr(expr) {
        return None;
    }
    if let Some((v, key)) = var_prop_named(expr) {
        if v == var {
            return Some(DirectItem::Prop(key));
        }
    }
    if let Expr::Function {
        name,
        distinct: false,
        args,
    } = expr
    {
        if let [Expr::Variable(v)] = args.as_slice() {
            if v == var {
                if *name == "id" {
                    return Some(DirectItem::Id);
                }
                if *name == "elementid" {
                    return Some(DirectItem::ElementId);
                }
                if *name == "labels" {
                    return Some(DirectItem::Labels);
                }
            }
        }
    }
    if scope.bound_invariant(expr) {
        return Some(DirectItem::Const { expr, cached: None });
    }
    None
}

/// Result of a profiled direct-projection run: the `QueryResult` plus the
/// `MATCH` survivor count and logical bytes of the returned cells so `PROFILE`
/// stamps the exact same `BatchChain` + fused-`RETURN` metrics as the clause loop.
pub(super) struct DirectReturnProfiled {
    pub(super) result: QueryResult,
    pub(super) matched_rows: u64,
    pub(super) returned_rows: u64,
    pub(super) returned_bytes: u64,
}

/// Try to answer a 2-clause `[MATCH, RETURN]` part directly on
/// `ZeroHopBatchPlan`, delivering either landed rows or streamed batches
/// according to `terminal`. Returns `Ok(None)` to decline to the clause loop.
pub(super) fn try_zero_hop_direct_return(
    ctx: ExecCtx<'_>,
    clauses: &[Clause],
    rows: &[Row],
    terminal: &mut Terminal<'_, '_>,
) -> Result<Option<QueryResult>> {
    Ok(run_direct_return(ctx, clauses, rows, terminal, false)?.map(|out| out.result))
}

/// Profiled twin of [`try_zero_hop_direct_return`] called from `exec/match_arm.rs`
/// when a `PROFILE` site is attached so `PROFILE` executes the identical
/// `BatchChain` direct-projection operator and records exact `rows`, `db_hits`,
/// `node_reads`, and `returned_bytes`.
pub(super) fn try_zero_hop_direct_return_profiled(
    ctx: ExecCtx<'_>,
    clauses: &[Clause],
    rows: &[Row],
) -> Result<Option<DirectReturnProfiled>> {
    let mut land = Terminal::Land;
    run_direct_return(ctx, clauses, rows, &mut land, true)
}

fn run_direct_return(
    ctx: ExecCtx<'_>,
    clauses: &[Clause],
    rows: &[Row],
    terminal: &mut Terminal<'_, '_>,
    compute_bytes: bool,
) -> Result<Option<DirectReturnProfiled>> {
    let [Clause::Match {
        optional: false,
        patterns,
        where_clause,
        match_mode: MatchMode::DifferentRelationships,
        search: None,
        ..
    }, Clause::Return {
        distinct: false,
        group_by: None,
        items,
        order,
        skip,
        limit,
    }] = clauses
    else {
        return Ok(None);
    };
    if !order.is_empty() || items.is_empty() || has_star_item(items) {
        return Ok(None);
    }
    let [path] = patterns.as_slice() else {
        return Ok(None);
    };
    let [seed] = rows else {
        return Ok(None);
    };

    let conjuncts = where_clause
        .as_ref()
        .map(flatten_and_owned)
        .unwrap_or_default();
    let Some(batch_plan) = prepare_zero_hop_batch(ctx, rows, path, &conjuncts) else {
        return Ok(None);
    };
    let var = batch_plan.var().clone();
    let scope = ctx.value_scope();
    let mut compiled = Vec::with_capacity(items.len());
    for item in items {
        let Some(direct) = compile_direct_item(item, &var, scope) else {
            return Ok(None);
        };
        compiled.push(direct);
    }

    let ExecCtx { graph, params, .. } = ctx;
    let columns = return_columns(items, || Ok(Vec::new()))?;
    let bounds = resolve_page_bounds(graph, params, skip.as_ref(), limit.as_ref())?;
    let want = bounds.limit.and_then(|l| bounds.skip.checked_add(l));

    if bounds.answers_nothing() {
        if let Terminal::Stream(sink) = terminal {
            sink.columns(&columns)?;
        }
        return Ok(Some(DirectReturnProfiled {
            result: QueryResult::intermediate(columns, Vec::new(), graph.stats()),
            matched_rows: 0,
            returned_rows: 0,
            returned_bytes: 0,
        }));
    }

    let mut skip_left = bounds.skip;
    let mut limit_left = bounds.limit;
    let mut matched_rows: u64 = 0;
    let mut returned_rows: u64 = 0;
    let mut data: Vec<Vec<Value>> = Vec::new();
    let mut retained = graph.retain_bytes(0)?;
    let mut announced = false;

    batch_plan.run_bounded(want, |survivors| {
        matched_rows += survivors.len() as u64;
        let drop_n = skip_left.min(survivors.len());
        skip_left -= drop_n;
        let slice = &survivors[drop_n..];
        let take_n = limit_left.map_or(slice.len(), |left| slice.len().min(left));
        if let Some(left) = limit_left.as_mut() {
            *left -= take_n;
        }
        let slice = &slice[..take_n];
        if slice.is_empty() {
            return Ok(());
        }
        match terminal {
            Terminal::Land => {
                data.reserve(slice.len());
                for &id in slice {
                    let mut row_vals = Vec::with_capacity(compiled.len());
                    for item in &mut compiled {
                        row_vals.push(item.eval(graph, seed, params, id)?);
                    }
                    retained.add_row(graph, &row_vals)?;
                    data.push(row_vals);
                }
                returned_rows += slice.len() as u64;
            }
            Terminal::Stream(sink) => {
                if !announced {
                    sink.columns(&columns)?;
                    announced = true;
                }
                let mut cells = Vec::with_capacity(slice.len());
                for &id in slice {
                    let mut row_vals = Vec::with_capacity(compiled.len());
                    for item in &mut compiled {
                        row_vals.push(item.eval(graph, seed, params, id)?);
                    }
                    cells.push(row_vals);
                }
                graph.check_result_expansion(&cells)?;
                returned_rows += cells.len() as u64;
                if matches!(sink.batch(cells)?, BatchFlow::Stop) {
                    return Err(Error::cancelled());
                }
            }
        }
        Ok(())
    })?;

    if let Terminal::Stream(sink) = terminal {
        if !announced {
            sink.columns(&columns)?;
        }
    }

    let returned_bytes = if compute_bytes {
        let col_bytes: u64 = columns
            .iter()
            .map(|c| relate_core::str_logical_bytes(c))
            .sum();
        data.iter()
            .map(|row| col_bytes + row.iter().map(Value::logical_bytes).sum::<u64>())
            .sum()
    } else {
        0
    };

    Ok(Some(DirectReturnProfiled {
        result: QueryResult::intermediate(columns, data, graph.stats()),
        matched_rows,
        returned_rows,
        returned_bytes,
    }))
}
