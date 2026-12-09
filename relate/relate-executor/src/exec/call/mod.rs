//! `CALL { }` subqueries, `CALL IN TRANSACTIONS`, conditional
//! branches, and part finishing.

use std::collections::{BTreeMap, HashSet};

use relate_core::{Error, Result, Value};
use relate_ir::{Clause, Projection, Query};
use relate_names::SmallName;

use crate::ctx::QueryCtx;
use crate::eval::is_agg_expr;
use crate::graph::QueryStats;
use crate::overlay::ExecGraph;
use crate::row::Row;

mod body_entry;
mod conditional;
mod feed;
pub(crate) mod in_transactions;
mod in_tx_profile;
pub(crate) mod in_tx_strategy;
mod shared;

pub(crate) use body_entry::execute_expression_body;
use body_entry::{
    execute_query_scoped, execute_query_seeded, execute_query_seeded_in_scope, ArmColumns,
    BodyEntry, BodyScope,
};

pub(in crate::exec) use conditional::exec_conditional;
pub(crate) use feed::{call_subquery_feed, exec_call_subquery};
pub(crate) use in_transactions::exec_call_in_transactions;
#[cfg(test)]
pub(crate) use in_transactions::transaction_error_message;

use super::row_production::body_projects_rows;
use super::scope::{
    has_star_item, nested_seed_row, push_unique, scope_names_before_call, terminal_return_items,
    visible_keys, ExecScope, Scope,
};
use super::{materialize_rows, QueryResult};

/// `CALL { }` clause shape, bundled to keep the executors under the
/// argument-count lint.
#[derive(Clone, Copy)]
pub(crate) struct SubquerySpec<'a> {
    pub query: &'a Query,
    pub optional: bool,
    pub scope: &'a relate_ir::CallScope,
}

/// The seed row of one outer row for a `CALL (vars) { … }` body — the
/// imported bindings. An import the clause's planner scope promises must
/// survive every row-shape pass (the `UNWIND` source strip, the liveness
/// trim, the `OPTIONAL CALL` null-pad); a miss is therefore an internal
/// error, reported rather than turned into a panic.
fn import_seed(vars: &[SmallName], outer: &Row) -> Result<Row> {
    vars.iter()
        .map(|name| {
            // Row reads and the seed row's String keys bridge here.
            let value = name
                .with_str(|text| import_value(text, "imported variable", outer.get_name(name)))?;
            Ok((name.to_string(), value))
        })
        .collect()
}

/// One import's value out of the row that seeds the body — the one
/// read-and-report of the planner's import invariant: a name the clause's
/// scope promises must survive every row-shape pass (the `UNWIND` source
/// strip, the liveness trim, the `OPTIONAL CALL` null-pad), so a miss is an
/// internal error naming the import, reported rather than turned into a
/// panic.
fn import_value(name: &str, site: &str, value: Option<&Value>) -> Result<Value> {
    value.cloned().ok_or_else(|| {
        Error::internal(format!(
            "planner-scope invariant: {site} `{name}` must be in the outer row"
        ))
    })
}

/// The seed row one outer row gives a `CALL { … }` body — the one
/// `CallScope` → seed-row policy. The `(*)` scope hands the body the outer
/// row minus the enclosing clause engine's internal columns
/// ([`nested_seed_row`]): a parked `__ord*`/`__agg_*` slot is the enclosing
/// clause's state, never a binding the body may read as its own. The naked
/// scope imports only the names its leading importing `WITH` pulls in
/// ([`naked_import_row`]); a `(vars)` import list names its bindings explicitly,
/// so it needs no strip ([`import_seed`]).
fn scope_seed(
    graph: &ExecGraph<'_>,
    query: &Query,
    scope: &relate_ir::CallScope,
    outer: &Row,
) -> Result<Row> {
    match scope {
        relate_ir::CallScope::None => {
            naked_import_row(query.parts.iter(), &nested_seed_row(graph, outer))
        }
        relate_ir::CallScope::Wildcard => Ok(nested_seed_row(graph, outer)),
        relate_ir::CallScope::Vars(vars) => import_seed(vars, outer),
    }
}

/// The ordered, deduplicated names that naked `CALL { … }` arms pull in from
/// `visible` through their leading importing `WITH` clauses. Shared by
/// [`naked_import_row`] (building a seed row) and [`naked_import_names`]
/// (deriving export columns without a row).
fn naked_import_names_for<'q>(
    parts: impl IntoIterator<Item = &'q relate_ir::SingleQuery>,
    visible: &std::collections::BTreeSet<String>,
) -> Vec<String> {
    let mut imported = Vec::new();
    // The one classification of "this arm imports": the typed payload the
    // names are then read off. An arm without one contributes nothing.
    for with in parts
        .into_iter()
        .filter_map(|part| part.leading_importing_with())
    {
        for name in with.imports(visible) {
            push_unique(&mut imported, name);
        }
    }
    imported
}

/// The naked `CALL { … }` seed: exactly the names the given UNION arms'
/// leading importing `WITH`s pull in from `source` (CIP-141's legacy
/// import form — the front end's own rule,
/// [`relate_ir::SingleQuery::leading_imports`]) and nothing at all for an
/// arm without one. Seeding the whole outer row instead correlated the body
/// silently: a name the body rebinds (`MATCH (n)`) met the outer row's
/// binding and was evaluated as a pre-bound join, so counts, filters and
/// writes covered the outer row's node only (REL8-2023 issue 50).
///
/// One read for both consumers — the stage seed (every arm, over the
/// stripped outer row) and the per-arm restriction
/// ([`execute_query_seeded_in_scope`], one arm, over the stage seed), which
/// is what keeps one arm's imports out of an arm that imports none.
fn naked_import_row<'q>(
    parts: impl IntoIterator<Item = &'q relate_ir::SingleQuery>,
    source: &Row,
) -> Result<Row> {
    // `visible` is the key set of whatever row seeds this call — the stage
    // seed's caller passes the stripped outer row, the per-arm restriction
    // passes the stage seed — i.e. exactly the names an import may name at
    // that site.
    let visible: std::collections::BTreeSet<String> = source.keys().cloned().collect();
    let mut seed = Row::new();
    for name in naked_import_names_for(parts, &visible) {
        let value = import_value(&name, "the naked CALL import", source.get(&name))?;
        seed.insert(name, value);
    }
    Ok(seed)
}

/// The import set a body run excludes from its merge: the seed's own
/// keys, only under a scope clause. `None` therefore means the naked form,
/// which is what the body scope's one `for_call` construction turns into
/// the body's form; the per-row path derives the set from its fresh seed,
/// the shared fast path passes the check set it already reduced at
/// construction.
fn scope_imports(scope: &relate_ir::CallScope, seed: &Row) -> Option<HashSet<String>> {
    scope
        .has_scope_clause()
        .then(|| seed.keys().cloned().collect())
}

/// The one row-merge policy of both subquery paths: the body's export
/// overlays the outer row except for the `excluded` column names, which
/// always keep the outer row's own value. Callers pass the scope clause's
/// imported names (both the per-row path and the shared plan's check set);
/// the naked form excludes nothing — its imports are per arm and its
/// exports are never pass-throughs.
fn merge_body_export(
    outer: &Row,
    columns: &[String],
    values: &[Value],
    excluded: &HashSet<String>,
) -> Row {
    let mut merged = outer.clone();
    for (col, value) in project_row(columns, values).filter(|(col, _)| !excluded.contains(col)) {
        merged.insert(col, value);
    }
    merged
}

/// The one empty-body policy: `OPTIONAL CALL` null-pads the outer row,
/// plain `CALL` drops it.
fn empty_body_row(graph: &ExecGraph<'_>, row: Row, spec: &SubquerySpec<'_>) -> Result<Option<Row>> {
    if spec.optional {
        Ok(Some(null_pad_call_row(graph, row, spec.query, spec.scope)?))
    } else {
        Ok(None)
    }
}

pub(crate) fn call_subquery_row(
    graph: &ExecGraph<'_>,
    outer: &Row,
    query: &Query,
    scope: &relate_ir::CallScope,
    params: &BTreeMap<String, Value>,
    qctx: QueryCtx<'_>,
) -> Result<Vec<Row>> {
    // The seed row is the imported bindings — the one CallScope → seed
    // policy lives in [`scope_seed`].
    let seed = scope_seed(graph, query, scope, outer)?;
    // The seed is the body's importing scope: every binding it carries stays
    // visible to the whole body, even across a `WITH` that does not project
    // it (the scoped clause loop re-attaches a dropped binding after
    // the projection, so it is never injected as a grouping key and a
    // keyless aggregation over an emptied input keeps its identity row).
    // This supersedes the `query_with_persistent_imports` rewrite: the
    // scoped clause loop preserves the same bindings without altering the
    // body's `WITH` items.
    //
    // The seed's own keys ARE the scope clause's import set (the `(vars)`
    // list it was built from, or the `(*)` form's visible outer names) —
    // one derivation, not a parallel walk. The naked form's seed carries
    // only its arms' leading imports, so it has no exclusion set either
    // (its arms' exports are never pass-throughs).
    let imported = scope_imports(scope, &seed);
    // The one CALL-body scope construction — the shared fast path
    // (`call/feed.rs`) and the null-pad path take the same one: the
    // import set alone decides the form.
    let result = execute_query_scoped(graph, query, params, seed, imported.as_ref(), qctx)?;
    // A part merges its rows back only when the body's FINAL stage projects
    // a statement result (`body_projects_rows` — the same trailing-clause
    // classification the conditional branch body and the nested-call
    // refinement use; a schema/admin DDL command's empty result must not
    // suppress the pass-through).
    if !body_projects_rows(query) {
        return Ok(vec![outer.clone()]);
    }
    let excluded = imported.unwrap_or_default();
    let mut produced = Vec::new();
    for values in result.rows {
        // Exclusion is by column name: imported bindings pass through from
        // the outer row instead of being overwritten by the body's export.
        produced.push(merge_body_export(
            outer,
            &result.columns,
            &values,
            &excluded,
        ));
    }
    Ok(produced)
}

/// One outer row's product from a subquery body: the per-row
/// statement-engine invocation ([`call_subquery_row`]) plus the
/// `OPTIONAL CALL` empty-body pad — the one tail every per-row consumer
/// runs (the `IN TRANSACTIONS` per-row path, the streamed feed's
/// [`SubquerySource`](feed::SubquerySource) `open`), so the pad policy
/// has one home beside the invocation it pads.
pub(crate) fn row_product(
    graph: &ExecGraph<'_>,
    row: &Row,
    optional: bool,
    query: &Query,
    scope: &relate_ir::CallScope,
    params: &BTreeMap<String, Value>,
    qctx: QueryCtx<'_>,
) -> Result<Vec<Row>> {
    let mut produced = call_subquery_row(graph, row, query, scope, params, qctx)?;
    if produced.is_empty() {
        let spec = SubquerySpec {
            query,
            optional,
            scope,
        };
        produced.extend(empty_body_row(graph, row.clone(), &spec)?);
    }
    Ok(produced)
}

/// Zip a `QueryResult`'s columns with one row's values into `(name, value)`
/// pairs — the one projection both row-merge paths use. The engine keeps
/// exactly one value per column; a mismatch is a bug, so the widths are
/// asserted rather than silently truncated (in release `zip` would truncate
/// without the check).
fn project_row<'a>(
    columns: &'a [String],
    values: &'a [Value],
) -> impl Iterator<Item = (String, Value)> + 'a {
    assert_eq!(
        columns.len(),
        values.len(),
        "QueryResult invariant: every row has one value per column"
    );
    columns.iter().cloned().zip(values.iter().cloned())
}

/// The names a `CALL { … }` body exports into the enclosing row's scope,
/// delegated to [`relate_planner::call_subquery_export_columns`] so
/// `OPTIONAL CALL` null-padding ([`null_pad_call_row`]) and planner
/// validation agree on one rule across `RETURN *`, `NEXT`, `WHEN`/`ELSE`,
/// nested `CALL`, `SHOW … YIELD`, and `REPORT STATUS`.
///
/// The incoming scope passed to the planner matches [`scope_seed`]'s
/// `CallScope` policy: a naked `CALL` receives only what its leading
/// importing `WITH` clauses pull in (so `RETURN *` inside a naked
/// `OPTIONAL CALL` never re-exports — and clobbers with `NULL` — outer
/// variables the body never imported), `CALL (*)` receives the outer row's
/// visible keys, and `CALL (vars)` carries its imports directly on `scope`.
pub(crate) fn call_export_columns(
    graph: &ExecGraph<'_>,
    query: &Query,
    scope: &relate_ir::CallScope,
    outer: Option<&Row>,
) -> Result<Vec<String>> {
    let pre_call = outer
        .map(|row| visible_keys(graph, row))
        .unwrap_or_default();
    call_export_columns_from_pre_call(query, scope, pre_call)
}

/// Shared `CallScope` → planner-incoming mapping for both
/// [`call_export_columns`] (from an outer row) and
/// [`concluding_call_columns`] (from the clauses preceding the CALL).
fn call_export_columns_from_pre_call(
    query: &Query,
    scope: &relate_ir::CallScope,
    pre_call: Vec<String>,
) -> Result<Vec<String>> {
    let incoming = match scope {
        relate_ir::CallScope::None => naked_import_names(query, &pre_call),
        relate_ir::CallScope::Wildcard => pre_call,
        relate_ir::CallScope::Vars(_) => Vec::new(),
    };
    relate_planner::call_subquery_export_columns(query, scope, &incoming)
}

/// The names a naked `CALL { … }` body's leading importing `WITH` clauses
/// pull in from `pre_call` (the scope standing before the `CALL`) — the
/// name-only counterpart of [`naked_import_row`] used when the outer row
/// has already been merged with the body's exports or is empty.
fn naked_import_names(query: &Query, pre_call: &[String]) -> Vec<String> {
    let visible: std::collections::BTreeSet<String> = pre_call.iter().cloned().collect();
    naked_import_names_for(&query.parts, &visible)
}

/// A body's final-stage terminal `RETURN` projection — read by the `IN
/// TRANSACTIONS` failed-batch row's per-row evaluation
/// (`call::in_transactions`). `None` when the stage does not conclude in
/// a `RETURN` (a `WHEN` body, `FINISH`, a write).
fn final_export_items(stage: &Query) -> Option<(&[Clause], &[Projection])> {
    // A `Query` invariantly carries at least one part — the same invariant
    // the subquery fold in this file asserts.
    let part = stage
        .parts
        .first()
        .expect("a Query invariantly carries at least one part");
    terminal_return_items(part)
}

/// Whether a body's export projection is a plain per-row projection — no
/// `*` item to expand, no aggregate to fold — so a caller without the
/// body's rows (a rolled-back IN TRANSACTIONS batch) can still evaluate
/// it over an import seed.
fn plain_per_row_projection(items: &[Projection]) -> bool {
    !has_star_item(items) && !items.iter().any(|item| is_agg_expr(&item.expr))
}

fn null_pad_call_row(
    graph: &ExecGraph<'_>,
    mut row: Row,
    query: &Query,
    scope: &relate_ir::CallScope,
) -> Result<Row> {
    for column in call_export_columns(graph, query, scope, Some(&row))? {
        row.insert(column, Value::Null);
    }
    Ok(row)
}

/// Result columns for a part that concludes with a CALL instead of a
/// RETURN (ADR-0210): a concluding `CALL proc()` with an explicit `YIELD`
/// list projects the list's effective (post-alias) names; the
/// no-`YIELD`/`YIELD *` standalone form projects its own output rows'
/// visible keys (historical behavior) — the rows a lone concluding call
/// leaves are the call's output rows, so their keys are the declared
/// default columns. A concluding `CALL { … }` subquery projects exactly
/// the body's exported columns — its terminal RETURN's output names. A
/// unit/write-only body exports nothing and the result is empty. Returns an
/// empty `Vec` when the part does not conclude with a CALL (or a RETURN
/// already produced the result). A `REPORT STATUS AS <var>` column never
/// appears here: the planner rejects REPORT STATUS without a following
/// RETURN, so the status column only surfaces through that trailing
/// RETURN.
fn concluding_call_columns(
    graph: &ExecGraph<'_>,
    clauses: &[Clause],
    rows: &[Row],
    part_scope: Option<&ExecScope>,
) -> Result<Vec<String>> {
    // One dispatch on the part's concluding clause — a `RETURN` ends its
    // part by construction, so the last clause is the only position the
    // conclusion rule ever reads. Empty means no concluding CALL result.
    match clauses.last() {
        Some(Clause::CallSubquery { query, scope, .. }) => {
            // Derive the scope standing BEFORE the concluding CALL from
            // the preceding clauses + NEXT seed columns (and any enclosing
            // scope bindings), never from the post-CALL `rows`: after the
            // CALL runs, `rows` already carries the body's merged exports,
            // which for `CALL (*)` would falsely land in `excluded_imports`
            // and suppress the body's own output columns.
            let pre_call = scope_names_before_call(
                graph,
                &clauses[..clauses.len() - 1],
                Scope::from(part_scope),
            )?;
            // A unit/write-only body exports nothing (empty vec): pass-through
            // outer rows must not leak as column-less result rows.
            call_export_columns_from_pre_call(query, scope, pre_call)
        }
        Some(Clause::Call { yield_items, .. }) => {
            // The procedure call must CONCLUDE the part: a call an update
            // follows (`CALL db.ping() YIELD success CREATE (:Z)`) has no
            // statement result — its yielded columns never leak out
            // through the update's surviving rows.
            //
            // The columns are the call's DECLARED shape, never a row
            // accident: an explicit `YIELD` list's effective (post-alias)
            // names are the columns, in source order; the no-`YIELD` /
            // `YIELD *` standalone form's rows are the call's own output
            // rows, so their visible keys are the declared defaults
            // (historical order: the row's own visible key order,
            // unsorted).
            Ok(match yield_items {
                relate_ir::YieldItems::Named(_) => yield_items
                    .effective_names()
                    .map(SmallName::to_string)
                    .collect(),
                relate_ir::YieldItems::Default | relate_ir::YieldItems::Star => rows
                    .first()
                    .map(|row| visible_keys(graph, row))
                    .unwrap_or_default(),
            })
        }
        _ => Ok(Vec::new()),
    }
}

/// The one concluding-CALL finisher (ADR-0210): when no clause produced a
/// result, project the concluding CALL's columns over the surviving rows;
/// otherwise fall back to an empty result. `stats` is the caller's stats
/// source — `graph.stats()` on the write path (`execute_plan_stage_seeded`),
/// `QueryStats::default()` on the read path (`execute_part_read_seeded`),
/// whose wrapper resets stats on the way out regardless.
pub(crate) fn concluding_part_result(
    graph: &ExecGraph<'_>,
    clauses: &[Clause],
    rows: &mut [Row],
    last_result: Option<QueryResult>,
    part_scope: Option<&ExecScope>,
    stats: QueryStats,
) -> Result<QueryResult> {
    if let Some(result) = last_result {
        return Ok(result);
    }
    let columns = concluding_call_columns(graph, clauses, rows, part_scope)?;
    if !columns.is_empty() {
        let data = materialize_rows(rows, &columns);
        return Ok(QueryResult::intermediate(columns, data, stats));
    }
    Ok(QueryResult::intermediate(Vec::new(), Vec::new(), stats))
}

#[cfg(test)]
mod tests;
