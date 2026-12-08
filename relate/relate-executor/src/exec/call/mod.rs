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
    has_star_item, nested_seed_row, return_columns, star_scope_names, terminal_return_items,
    visible_keys,
};
use super::{materialize_rows, QueryResult};

/// `CALL { }` clause shape (CIP-141/CIP-32), bundled to
/// keep the executors under the argument-count lint.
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
    // The one classification of "this arm imports": the typed payload the
    // names are then read off. An arm without one contributes nothing.
    for with in parts
        .into_iter()
        .filter_map(|part| part.leading_importing_with())
    {
        for name in with.imports(&visible) {
            let value = import_value(&name, "the naked CALL import", source.get(&name))?;
            seed.insert(name, value);
        }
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
fn empty_body_row(
    graph: &ExecGraph<'_>,
    row: Row,
    optional: bool,
    query: &Query,
    scope: &relate_ir::CallScope,
) -> Option<Row> {
    optional.then(|| null_pad_call_row(graph, row, query, scope))
}

/// The names a `CALL { … }` scope imports from the outer row — the export
/// set's derivation (`call_export_columns`). A `(vars)` list names its
/// bindings; the naked scope imports nothing; the `(*)` scope imports the
/// outer row's visible names ([`visible_keys`] = the row minus the
/// enclosing clause engine's internal columns, the same set the stripped
/// seed binds). `None` (no row to derive from, e.g. a columns-only
/// question over an empty table) imports nothing — the star expansion then
/// falls back to the declared scope.
fn imported_names(
    graph: &ExecGraph<'_>,
    scope: &relate_ir::CallScope,
    outer: Option<&Row>,
) -> HashSet<String> {
    // The scope's own spelling of the imported names, derived without a
    // seed row so there is no fallible step to default: a `(vars)` list
    // names its bindings (exactly the keys [`import_seed`] would build),
    // the naked scope imports nothing (the [`scope_imports`] scope-clause
    // gate), and `(*)` imports the outer row's visible names (exactly the
    // keys [`nested_seed_row`] would bind). `None` — no row to derive
    // from, e.g. a columns-only question over an empty table — imports
    // nothing, and the star expansion falls back to the declared scope.
    match scope {
        // Text render: the imported-name set is the String scope domain.
        relate_ir::CallScope::Vars(vars) => vars.iter().map(|name| name.to_string()).collect(),
        relate_ir::CallScope::None => HashSet::new(),
        relate_ir::CallScope::Wildcard => outer
            .map(|row| visible_keys(graph, row).into_iter().collect())
            .unwrap_or_default(),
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
        produced.extend(empty_body_row(graph, row.clone(), optional, query, scope));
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

/// The names a `CALL { … }` body exports into the enclosing row's scope: the
/// shared [`return_columns`] set of its terminal `RETURN` — a `*` item
/// expanded from the body's declared scope via `star_scope_names`, its
/// sibling items appended after it — minus the `(vars)` imports. Both
/// runtime consumers take it as given: the `OPTIONAL CALL` null-pad
/// ([`null_pad_call_row`]) and the concluding CALL's result columns
/// ([`concluding_call_columns`]).
///
/// This is the runtime export set, not the front's admission set: the front's
/// `call_subquery_exports` threads the outer scope through the body's `WITH`s
/// and every introducing clause arm, so it is only as equal to this as
/// `star_scope_names`'s doc says the declared-scope walk is.
pub(crate) fn call_export_columns(
    graph: &ExecGraph<'_>,
    query: &Query,
    scope: &relate_ir::CallScope,
    outer: Option<&Row>,
) -> Vec<String> {
    // The columns-only path's imported set (`imported_names` — the per-row
    // merge derives its own set from the seed it just built instead):
    // `None` imports nothing, `(*)` imports every visible outer name,
    // `(vars)` names its bindings. An exported name that is an import is a
    // pass-through, never a new column.
    let imported = imported_names(graph, scope, outer);
    stage_export_columns(query.final_stage(), &imported)
}

/// One stage's exported names: the shared [`return_columns`] set of its
/// terminal `RETURN` minus the stage's imports. Empty when
/// the stage's last clause is not a `RETURN` (a `WHEN` body, `FINISH`, a
/// write) — such a stage has no projected export shape to agree on.
fn stage_export_columns(stage: &Query, imported: &HashSet<String>) -> Vec<String> {
    let Some((clauses, items)) = final_export_items(stage) else {
        return Vec::new();
    };
    return_columns(items, || star_scope_names(clauses))
        .into_iter()
        .filter(|name| !imported.contains(name.as_str()))
        .collect()
}

/// A body's final-stage export projection — the final stage's first part
/// through [`terminal_return_items`] — the one derivation every
/// export-shape consumer reads: [`stage_export_columns`]'s column walk
/// here, and the IN TRANSACTIONS failed-batch row's per-row evaluation
/// (`call::in_transactions`). `None` when the stage does not conclude in
/// a `RETURN` (a `WHEN` body, `FINISH`, a write) — such a body has no
/// projected export shape to agree on.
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
) -> Row {
    for column in call_export_columns(graph, query, scope, Some(&row)) {
        row.insert(column, Value::Null);
    }
    row
}

/// Result columns for a part that concludes with a CALL instead of a
/// RETURN (ADR-0210): a concluding `CALL proc()` with an explicit `YIELD`
/// list projects the list's effective (post-alias) names; the
/// no-`YIELD`/`YIELD *` standalone form projects its own output rows'
/// visible keys (historical behavior) — the rows a lone concluding call
/// leaves are the call's output rows, so their keys are the declared
/// default columns. A concluding `CALL { … }` subquery projects exactly
/// the body's exported columns — its terminal RETURN's output names. A
/// unit/write-only body exports nothing and the result is empty. Returns
/// `None` when the part does not conclude with a CALL (or a RETURN
/// already produced the result). A `REPORT STATUS AS <var>` column never
/// appears here: the planner rejects REPORT STATUS without a following
/// RETURN, so the status column only surfaces through that trailing
/// RETURN.
fn concluding_call_columns(
    graph: &ExecGraph<'_>,
    clauses: &[Clause],
    rows: &[Row],
) -> Option<Vec<String>> {
    // One dispatch on the part's concluding clause — a `RETURN` ends its
    // part by construction, so the last clause is the only position the
    // conclusion rule ever reads.
    match clauses.last() {
        // A `RETURN` already produced the result.
        Some(Clause::Return { .. }) => None,
        Some(Clause::CallSubquery { query, scope, .. }) => {
            let columns = call_export_columns(graph, query, scope, rows.first());
            // A unit/write-only body exports nothing: the statement result
            // is empty (no columns, no rows), matching the pre-ADR-0210
            // behavior for concluding subqueries — pass-through outer rows
            // must not leak as column-less result rows. (A concluding
            // `REPORT STATUS` column never reaches here: the planner
            // rejects REPORT STATUS without a following RETURN.)
            (!columns.is_empty()).then_some(columns)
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
            // unsorted). Both concluding arms decline with `None` on no
            // columns — the one encoding, shared with the subquery arm.
            let columns = match yield_items {
                relate_ir::YieldItems::Named(_) => yield_items
                    .effective_names()
                    .map(SmallName::to_string)
                    .collect(),
                relate_ir::YieldItems::Default | relate_ir::YieldItems::Star => rows
                    .first()
                    .map(|row| visible_keys(graph, row))
                    .unwrap_or_default(),
            };
            (!columns.is_empty()).then_some(columns)
        }
        _ => None,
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
    stats: QueryStats,
) -> QueryResult {
    last_result
        .or_else(|| {
            concluding_call_columns(graph, clauses, rows).map(|columns| {
                let data = materialize_rows(rows, &columns);
                QueryResult::intermediate(columns, data, stats.clone())
            })
        })
        .unwrap_or(QueryResult::intermediate(Vec::new(), Vec::new(), stats))
}

#[cfg(test)]
mod tests;
