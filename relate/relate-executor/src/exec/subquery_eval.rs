//! The EXISTS/COUNT/COLLECT expression-subquery evaluators (the eval
//! layer's `crate::exec::eval_*_query` entry points, re-exported there):
//! the nested statement context, the LABS-193 existence probes, and the
//! three subquery engines.

use std::collections::BTreeMap;

use relate_core::{Error, Result, Value};
use relate_error::{ErrorKind, COUNT_UNION_MIX_MESSAGE};
use relate_ir::{
    part_concluding_clause, stage_concluding_clauses, Clause, Expr, PathPattern, Query,
};
use relate_names::SmallName;

use super::degree_count::ProvenHop;
use super::dispatch::run_nested_clauses;
use super::exists_probe;
use super::scope::{nested_seed_row, BodySeed, ExecScope, Scope};
use super::seeded_body::execute_expression_body;
use super::QueryResult;
use crate::ctx::QueryCtx;
use crate::overlay::ExecGraph;
use crate::procedure_registry::call_is_write;
use crate::row::Row;

/// The prepared nested body the three expression-subquery engines run:
/// the import-persistent rewrite, the fresh statement context, the
/// stripped seed row, and the inherited [`ExecScope`] — the VALUE
/// definitions in force around the expression, their bindings lifted
/// off the seed row, their names and star exclusion beside. One named
/// value, so each fact is named at the boundary instead of positioned.
struct NestedBody {
    query: Query,
    qctx: QueryCtx<'static>,
    seed: BodySeed,
    scope: ExecScope,
}

impl NestedBody {
    /// The one nested-body fold both expression-subquery engines read,
    /// whichever shape the body is — the chain-vs-flat routing of
    /// REL8-2028 spelled once, here: a `NEXT` chain is one pipeline judged
    /// on its final stage's rows (the seeded statement engine's, never a
    /// per-part fold), a flat body answers one clause-engine pass per part
    /// (ADR-0395). The inherited scope — the VALUE definitions surrounding
    /// the expression — threads through every arm: the chain's statement
    /// engine reads it as its value scope, a flat part runs under it with
    /// the body's own VALUE definitions layered in. `step` sees one row count —
    /// a chain's final stage's, or one flat part's — and answers whether the
    /// body's answer is decided (EXISTS stops at the first non-empty count;
    /// COUNT sums them all); the fold returns whether `step` said done. The
    /// body-rows answer is decided on the flat arm, once: a part's
    /// concluding result counts as its rows — a `RETURN`'s, a catalog
    /// `SHOW`'s — except a part concluding in a void call, which counts the
    /// driving rows the call passed through (a lone void-call body its one
    /// unit row): the terminal call's empty unit result is the
    /// statement-boundary fact, never the body's rows.
    fn fold(
        &self,
        graph: &ExecGraph<'_>,
        params: &BTreeMap<String, Value>,
        mut step: impl FnMut(usize) -> bool,
    ) -> Result<bool> {
        let query = &self.query;
        if query.next.is_some() {
            let result = self.execute_expression(graph, params)?;
            return Ok(step(result.rows.len()));
        }
        let mut stage_scope = self.scope.clone();
        let mut stage_seed = self.seed.to_row();
        // The definitions' base is the driving seed — also the row the
        // ladder carries into (the one base/rows alias) — and the
        // evaluate-and-carry ladder is the scope-owned seam
        // [`ExecScope::enter_defs_over_seed`], its clone guard included.
        stage_scope.enter_defs_over_seed(
            graph,
            &query.value_defs,
            params,
            std::slice::from_mut(&mut stage_seed),
        )?;
        for part in &query.parts {
            let mut part_scope = stage_scope.clone();
            let mut part_seed = stage_seed.clone();
            part_scope.enter_defs_over_seed(
                graph,
                &part.value_defs,
                params,
                std::slice::from_mut(&mut part_seed),
            )?;
            let (rows, last) = run_nested_clauses(
                graph,
                &part.clauses,
                params,
                vec![part_seed],
                self.qctx,
                Scope::from(Some(&part_scope)),
            )?;
            let count = if part_concluding_clause(&part.clauses).is_void_call() {
                rows.len()
            } else {
                last.as_ref()
                    .map(|result| result.rows.len())
                    .unwrap_or(rows.len())
            };
            if step(count) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Run the body through the seeded statement engine
    /// ([`execute_expression_body`]) under the inherited scope.
    fn execute_expression(
        &self,
        graph: &ExecGraph<'_>,
        params: &BTreeMap<String, Value>,
    ) -> Result<QueryResult> {
        execute_expression_body(
            graph,
            &self.query,
            params,
            &self.seed,
            &self.scope,
            self.qctx,
        )
    }
}

/// The one nested-body preparation the three expression-subquery engines
/// share: refuse a body that mutates the store (the planner's authored
/// message, the one admission all three evaluators read), strip the
/// enclosing clause engine's internal columns off the seed row (the
/// body's importing scope), rewrite the body so those imports persist
/// through its `WITH`s, and build the nested statement context — a fresh
/// context per ADR-0344 phase 2 (no statement text: a `SHOW TRANSACTIONS`
/// buried in an expression subquery reports an empty `currentQuery`; the
/// version inherited from the enclosing statement unless the body carries
/// its own preamble; the PROFILE facts never cross the boundary, the
/// clause engine running at the explicit `None` site). The budget never
/// rode the context (ADR-0395): every nested entry ticks the view-owned
/// counter at the engine entries, so a fresh context cannot reset it.
///
/// The seed is returned because the body must run on it, not on the
/// caller's row: a [`BodySeed`] holds the stripped row's bindings — a
/// `__`-prefixed column left among them would be imported as a persistent
/// binding and read by the body's projection as its own state
/// (`nested_seed_row`) — and, apart from them, the enclosing row's
/// `LOAD CSV` position, which the body's starting row carries but which is
/// never imported as a binding.
///
/// The inherited [`ExecScope`] rides it so every engine threads the
/// definitions into the body (a comprehension's path shadow drops its own
/// spelling from the scope). An expression subquery imports the
/// enclosing scope implicitly, and the persistent-import rewrite is what
/// keeps an imported name a grouping key of an aggregating `WITH`
/// (`Collect/Count/ExistsExpression` "Should not use outer scope
/// variables as grouping variables in aggregations dependency": an
/// emptied input must yield no rows, not the identity row). A `CALL`
/// subquery's explicit import is a different contract — `call` carries it
/// as a live scope, not as `WITH` items — so this rewrite stays on the
/// expression-subquery path only.
fn nested_body(
    graph: &ExecGraph<'_>,
    query: &Query,
    outer: &Row,
    path_shadow: Option<&SmallName>,
) -> Result<NestedBody> {
    let mut seed = nested_seed_row(graph, outer);
    // The inherited scope: the expression evaluator's active VALUE frame
    // (the named carrier, never a positional pair), its bindings lifted
    // off the seed row through the one per-row construction.
    let mut scope = graph
        .current_value_scope()
        .map_or_else(ExecScope::default, |frame| {
            ExecScope::lifted(&frame, seed.bindings())
        });
    if let Some(shadowed) = path_shadow {
        shadowed.with_str(|text| seed.remove_binding(text));
        scope = scope.without_shadowed(shadowed);
    }
    let imported: Vec<String> = seed
        .bindings()
        .keys()
        .filter(|name| !scope.value_names().contains(*name))
        .cloned()
        .collect();
    let query = relate_planner::query_with_persistent_imports(query, &imported);
    relate_planner::refuse_empty_body(&query)?;
    relate_planner::reject_subquery_expression_body(&query, &mut |name| {
        call_is_write(graph.base(), name)
    })?;
    let qctx = QueryCtx::new("");
    Ok(NestedBody {
        query,
        qctx,
        seed,
        scope,
    })
}

/// Existence fast path for [`eval_exists_query`]: the query-shape gate of
/// the LABS-193 probe family — one part, no UNION, no NEXT. The
/// clause-level ladder (the endpoint probe for a sole single-pattern
/// WHERE-less plain MATCH, then the depth-first walk) is owned by
/// `exists_probe::probe_multi_pattern_exists`; a body the ladder declines
/// returns `Ok(None)` and runs the engine.
fn exists_pattern_probe(
    graph: &ExecGraph<'_>,
    row: &Row,
    query: &Query,
    params: &BTreeMap<String, Value>,
) -> Result<Option<bool>> {
    if !query.is_single_flat_part() {
        return Ok(None);
    }
    exists_probe::probe_multi_pattern_exists(graph, row, &query.parts[0].clauses, params)
}

pub(crate) fn eval_exists_query(
    graph: &ExecGraph<'_>,
    row: &Row,
    params: &BTreeMap<String, Value>,
    query: &Query,
    path_shadow: Option<&SmallName>,
) -> Result<Value> {
    let body = nested_body(graph, query, row, path_shadow)?;
    if let Some(hit) = exists_pattern_probe(graph, &body.seed.borrowed_row(), &body.query, params)?
    {
        return Ok(Value::Bool(hit));
    }
    let hit = body.fold(graph, params, |count| count > 0)?;
    Ok(Value::Bool(hit))
}

/// Whether a UNION part explicitly projects a result: a direct trailing
/// `RETURN`, or a sole CIP-135 conditional part whose branch bodies do (a
/// conditional's own clause list carries no `Return`). The parser's
/// `branch_shape` owns the same classification for parsed text; this
/// is the executor's defense-in-depth spelling for callers that bypass it.
fn part_explicitly_returns(clauses: &[Clause]) -> bool {
    if let [Clause::Conditional {
        branches,
        else_query,
    }] = clauses
    {
        let inner = branches
            .first()
            .map(|(_, query)| query)
            .or(else_query.as_deref());
        return inner.is_some_and(|query| {
            query
                .parts
                .first()
                .is_some_and(|part| part_explicitly_returns(&part.clauses))
        });
    }
    matches!(clauses.last(), Some(Clause::Return { .. }))
}

/// The COUNT body's shape after its union-shape admission — the two
/// evaluation paths [`eval_count_query`] takes, each named by the shape
/// that selects it.
enum CountBodyShape {
    /// Every part omits its `RETURN`: the count is the body's row
    /// answer, whichever shape the body is ([`NestedBody::fold`] owns
    /// the chain-vs-flat routing).
    OmittedReturn,
    /// Every part explicitly returns: the seeded statement engine's rows
    /// are the count.
    ExplicitReturn,
}

/// The one kind-prefixed construction of the union-shape rules' raises —
/// both arms of [`admit_count_union_shapes`] share it, so the
/// `<Kind>: <message>` composition and the kind names live once.
fn count_union_shape_error(kind: ErrorKind, message: String) -> Error {
    Error::syntax(format!("{}: {message}", kind.as_str()))
}

/// The COUNT body's one union-shape admission — the statement-shape
/// rules over the parts' explicit-vs-omitted `RETURN` shapes
/// ([`part_explicitly_returns`]): some-but-not-all is the mix error, and
/// an all-omitted body joined by a plain `UNION` (not `UNION ALL`)
/// anywhere in the chain judges each arm's concluding clause by the 42N71
/// allowed-conclusion list (REL8-2678, live 2026.10.2:
/// `relate_planner::refused_arm_conclusion`, the IR half of the family)
/// — a feeding conclusion is refused naming the clause, a void call
/// without YIELD is the allowed unit form. `UNION ALL` joiners are
/// never judged. Both compositions are
/// rejected before this per-row scan ever runs for
/// parsed text — the parser's COUNT-site check
/// (`check_subquery_union_consistency`) first, then the front's
/// validate battery (`validate_count_subquery_union_shapes`, the
/// statically decidable home of the rules); this is the executor's
/// defense-in-depth spelling for callers that bypass validation (a
/// hand-built query, a future front gap), raising the identical
/// messages. Answers the body's surviving shape.
fn admit_count_union_shapes(query: &Query) -> Result<CountBodyShape> {
    let explicit = query
        .parts
        .iter()
        .filter(|part| part_explicitly_returns(&part.clauses))
        .count();
    if explicit > 0 && explicit < query.parts.len() {
        return Err(count_union_shape_error(
            ErrorKind::DifferentColumnsInUnion,
            COUNT_UNION_MIX_MESSAGE.to_string(),
        ));
    }
    if explicit == 0 {
        if query.union_all.iter().any(|all| !*all) {
            // The canonical concluding-clause enumeration
            // (`stage_concluding_clauses`) over the judgment's any-form
            // fold: its part invariants are unreachable here — the
            // shared nested-body admission refused every empty shape
            // before this scan runs.
            if let Some(offending) =
                stage_concluding_clauses(query.parts.iter().map(|part| &part.clauses[..]))
                    .find_map(relate_planner::refused_arm_conclusion)
            {
                return Err(count_union_shape_error(
                    ErrorKind::IncompleteQuery,
                    relate_parser::error::conclusion_refusal_message(offending),
                ));
            }
        }
        return Ok(CountBodyShape::OmittedReturn);
    }
    Ok(CountBodyShape::ExplicitReturn)
}

/// O(1) CSR degree fast path for a single-hop bound-anchor `COUNT { ... }`
/// subquery (e.g. `COUNT { MATCH (n)-[r:E]->() }` or `COUNT { (n)-[:E]->(:N) }`,
/// including the form produced by `optional_degree_count` for `OPTIONAL MATCH`
/// degree histograms).
///
/// Reuses [`ProvenHop::prove_pattern`] (ADR-0739) to prove clean adjacency,
/// self-loop safety for undirected hops, and target endpoint-label homogeneity,
/// then reads `typed_adj_len_resolved` without constructing a [`NestedBody`] or
/// walking the relationship list. Returns `Ok(None)` whenever any precondition
/// or concurrency check declines, falling through to the general evaluator.
fn try_eval_one_hop_degree(
    graph: &ExecGraph<'_>,
    row: &Row,
    query: &Query,
    path_shadow: Option<&SmallName>,
) -> Result<Option<Value>> {
    if !query.is_single_flat_part() || !query.value_defs.is_empty() {
        return Ok(None);
    }
    let part = &query.parts[0];
    if !part.value_defs.is_empty() {
        return Ok(None);
    }
    let match_clause = match part.clauses.as_slice() {
        [m @ Clause::Match { .. }] => m,
        [m @ Clause::Match { .. }, Clause::Return {
            distinct: false,
            group_by: None,
            items,
            order,
            skip: None,
            limit: None,
            ..
        }] if order.is_empty()
            && items
                .iter()
                .all(|item| matches!(item.expr, Expr::Variable(_) | Expr::Star)) =>
        {
            m
        }
        _ => return Ok(None),
    };
    let Clause::Match {
        optional: false,
        patterns,
        where_clause: None,
        search: None,
        ..
    } = match_clause
    else {
        return Ok(None);
    };
    let [path]: &[PathPattern] = patterns.as_slice() else {
        return Ok(None);
    };
    if path.is_shortest_path_function
        || path.selector.is_some()
        || path.needs_gpm()
        || path.nodes.len() != 2
        || path.rels.len() != 1
    {
        return Ok(None);
    }

    let is_imported =
        |var: &SmallName| path_shadow != Some(var) && var.with_str(|s| row.contains_key(s));
    if path.path_names().any(is_imported) {
        return Ok(None);
    }
    let rel = &path.rels[0];
    if rel.variable.as_ref().is_some_and(is_imported) {
        return Ok(None);
    }

    let left = &path.nodes[0];
    let right = &path.nodes[1];
    let left_bound = left.variable.as_ref().is_some_and(is_imported);
    let right_bound = right.variable.as_ref().is_some_and(is_imported);
    let (anchor, target, dir) = match (left_bound, right_bound) {
        (true, false) => (left, right, rel.direction),
        (false, true) => (right, left, rel.direction.flip()),
        _ => return Ok(None),
    };
    if anchor.declares_shape() || anchor.where_clause.is_some() {
        return Ok(None);
    }

    let anchor_var = anchor.variable.as_ref().expect("bound anchor has variable");
    let Some(anchor_val) = anchor_var.with_str(|s| row.get(s)) else {
        return Ok(None);
    };
    let Some(proof) = ProvenHop::prove_pattern(graph, rel, dir, target) else {
        return Ok(None);
    };
    graph.cancel_tick()?;
    let anchor_id = match anchor_val {
        Value::Null => return Ok(Some(Value::Int(0))),
        Value::Node(node) => node.id,
        _ => return Ok(None),
    };
    let degree = graph.typed_adj_len_resolved(anchor_id, dir, &proof.types);
    if !proof.is_still_valid(graph) {
        return Ok(None);
    }
    Ok(Some(Value::Int(degree as i64)))
}

pub(crate) fn eval_count_query(
    graph: &ExecGraph<'_>,
    row: &Row,
    params: &BTreeMap<String, Value>,
    query: &Query,
    path_shadow: Option<&SmallName>,
) -> Result<Value> {
    if let Some(count) = try_eval_one_hop_degree(graph, row, query, path_shadow)? {
        return Ok(count);
    }
    let body = nested_body(graph, query, row, path_shadow)?;
    match admit_count_union_shapes(&body.query)? {
        CountBodyShape::OmittedReturn => {
            let mut count = 0i64;
            body.fold(graph, params, |n| {
                // A part's row count converts as the explicit-return
                // arm's does; the bool-returning step cannot carry an
                // error, so the sum saturates.
                count = count.saturating_add(n as i64);
                false
            })?;
            Ok(Value::Int(count))
        }
        CountBodyShape::ExplicitReturn => {
            let result = body.execute_expression(graph, params)?;
            Ok(Value::Int(result.rows.len() as i64))
        }
    }
}

pub(crate) fn eval_collect_query(
    graph: &ExecGraph<'_>,
    row: &Row,
    params: &BTreeMap<String, Value>,
    query: &Query,
    path_shadow: Option<&SmallName>,
) -> Result<Value> {
    let body = nested_body(graph, query, row, path_shadow)?;
    let result = body.execute_expression(graph, params)?;
    if result.columns.len() != 1 {
        return Err(Error::syntax(
            "CollectExpressionMustReturnSingleColumn: COLLECT { } requires one column",
        ));
    }
    // ADR-0462: `COLLECT { … }` is a dynamic container construction — a
    // chained `WITH COLLECT { … } AS a` adds one level per clause and must
    // hit the checked seam like every other constructor.
    Value::checked_list(
        result
            .rows
            .into_iter()
            // The single-column guard above makes every row exactly one
            // value (the result columns' invariant) — a miss is internal
            // corruption, not a null to smuggle into the list.
            .map(|row| {
                row.into_iter()
                    .next()
                    .expect("QueryResult rows carry one value per column")
            })
            .collect::<Vec<_>>(),
    )
}
