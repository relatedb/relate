//! The prepared body entry — the fourth concern of the `CALL` family
//! (REL8-2047's module split): how a body's rows and columns are scoped
//! ([`BodyScope`]), the one seeding ladder every stage and UNION part
//! entry rides ([`ExecScope::under`], homed on the scope), the UNION
//! arms' column policy ([`ArmColumns`]), and the seeded core that folds
//! a body's parts and recurses into its NEXT stages
//! ([`execute_query_seeded_in_scope`]). Private to the `CALL` module:
//! its callers are the clause arms (`call_subquery_row`, the shared
//! fast path, the IN TRANSACTIONS strategy, the conditional branches)
//! and the expression-subquery engines.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};

use relate_core::{Result, Value};
use relate_ir::{Clause, Query};

use crate::ctx::{ExecCtx, QueryCtx};
use crate::overlay::ExecGraph;
use crate::row::Row;

use super::super::dispatch::run_nested_clauses;
use super::super::row_production::stage_projects_rows;
use super::super::scope::{carry_scope_bindings, ExecScope, Scope};
use super::super::seeded_count::resolve_seed_names;
use super::super::stage_walk::next_seeds;
use super::super::stats_short_circuit::SeedShape;
use super::super::{rows_as_result, QueryResult};
use super::naked_import_row;

/// The importing scope a body runs under, with the scope clause's import
/// set as a property of the mode rather than a second parallel parameter:
/// only a scope clause has one, so the invalid "imports without a scope"
/// combination is unrepresentable.
#[derive(Clone, Copy)]
pub(super) enum BodyScope<'a> {
    /// No importing scope: the statement's own rows ([`execute_query_seeded`]).
    Unscoped,
    /// The driving row is the body's importing scope but there is no import
    /// exclusion: a `WHEN` branch body (CIP-213's by-table semantics: the
    /// branch sees the whole driving row).
    RowScope(&'a Row),
    /// The naked `CALL { … }` body: each UNION arm sees only the names its
    /// own leading importing `WITH` pulls in ([`naked_import_row`]), so the arm
    /// loop restricts the seed per arm
    /// ([`execute_query_seeded_in_scope`]) instead of handing every arm
    /// the stage's union.
    NakedCall(&'a Row),
    /// A scope-clause `CALL (vars) { … }` / `CALL (*) { … }` body: the
    /// importing scope plus the import set its UNION arms drop
    /// before they are compared.
    Call {
        scope: &'a Row,
        imports: &'a HashSet<String>,
    },
}

impl<'a> BodyScope<'a> {
    /// The one construction of a CALL body's scope from its form — total
    /// over [`scope_imports`]'s own fact: a scope clause is exactly the
    /// form that carries an import set (`has_scope_clause`), so `None`
    /// can only be the naked form.
    fn for_call(seed: &'a Row, imports: Option<&'a HashSet<String>>) -> Self {
        match imports {
            Some(imports) => BodyScope::Call {
                scope: seed,
                imports,
            },
            None => BodyScope::NakedCall(seed),
        }
    }

    /// The row the body's bindings stay visible from (empty when unscoped).
    fn scope_row(&self) -> &Row {
        match self {
            BodyScope::Unscoped => crate::ctx::empty_row(),
            BodyScope::RowScope(scope)
            | BodyScope::NakedCall(scope)
            | BodyScope::Call { scope, .. } => scope,
        }
    }

    /// The scope clause's import set, when the body has one.
    fn imports(&self) -> Option<&HashSet<String>> {
        match self {
            BodyScope::Call { imports, .. } => Some(imports),
            BodyScope::Unscoped | BodyScope::RowScope(_) | BodyScope::NakedCall(_) => None,
        }
    }
}

pub(super) fn execute_query_seeded(
    graph: &ExecGraph<'_>,
    query: &Query,
    params: &BTreeMap<String, Value>,
    seeds: Vec<Row>,
    qctx: QueryCtx<'_>,
) -> Result<QueryResult> {
    execute_query_seeded_in_scope(
        graph,
        query,
        params,
        seeds,
        qctx,
        BodyEntry {
            scope: BodyScope::Unscoped,
            values: None,
            arms: ArmColumns::AsProduced,
        },
    )
}

/// Run a `COUNT`/`COLLECT`/`EXISTS` expression body over its driving `seed`
/// row: the unscoped core, with UNION arms comparing over their declared
/// names ([`ArmColumns::DeclaredOnly`]) so a `RETURN *` arm does not widen
/// by the outer bindings the body implicitly imports. `value_scope`, when
/// the enclosing statement carries VALUE definitions, threads their
/// constants into the body — the one scope an expression body ever gets.
pub(crate) fn execute_expression_body(
    graph: &ExecGraph<'_>,
    query: &Query,
    params: &BTreeMap<String, Value>,
    seed: Row,
    value_scope: Option<&ExecScope>,
    qctx: QueryCtx<'_>,
) -> Result<QueryResult> {
    let arms = ArmColumns::DeclaredOnly(&seed);
    execute_query_seeded_in_scope(
        graph,
        query,
        params,
        vec![seed.clone()],
        qctx,
        BodyEntry {
            scope: BodyScope::Unscoped,
            values: value_scope,
            arms,
        },
    )
}

/// Execute `query` with `seed` as both its only input row and its
/// importing-subquery scope (the scoped clause loop
/// [`run_nested_clauses`] runs under `Some(&scope)`): the seed is the
/// body's input, and every binding it carries stays visible for the whole
/// body. The one entry for scoped callers; the body-scope core below is
/// private because only the internal NEXT-stage recursion derives seeds
/// that legitimately diverge from the scope.
///
/// `body` is the clause's import set ([`scope_imports`]'s answer: a
/// scope clause is exactly the form that carries one, so `None` is the
/// naked form); a scope clause's UNION arms also drop its import columns
/// before they are compared, since a row-derived arm result carries the
/// whole row (imports included) while the planner's agreement is over
/// the exported names. The body's own VALUE definitions — the stage's
/// and each part's — are evaluated into the same scope and carried
/// through its parts and NEXT stages.
pub(super) fn execute_query_scoped(
    graph: &ExecGraph<'_>,
    query: &Query,
    params: &BTreeMap<String, Value>,
    seed: Row,
    imports: Option<&HashSet<String>>,
    qctx: QueryCtx<'_>,
) -> Result<QueryResult> {
    let scope = BodyScope::for_call(&seed, imports);
    execute_query_seeded_in_scope(
        graph,
        query,
        params,
        vec![seed.clone()],
        qctx,
        BodyEntry {
            scope,
            values: None,
            arms: ArmColumns::AsProduced,
        },
    )
}

/// How a body's UNION arms join the fold — the caller's base choice
/// ([`Self::AsProduced`], or [`Self::DeclaredOnly`] for a body driven
/// by an enclosing row) refined once per stage with the stage's own
/// facts (its import set, whether it projects rows, and whether a NEXT
/// stage consumes its output) by [`union_arm_policy`], the one
/// classifier that reads them off the `Query`. One enum carries both,
/// so a caller's choice and the stage's refinement are the same
/// vocabulary — never an input enum mapped to an output enum through
/// anonymous booleans.
#[derive(Clone, Copy)]
pub(crate) enum ArmColumns<'a> {
    /// Compare each arm as produced (the naked `CALL { … }` and
    /// conditional callers' historical rule).
    AsProduced,
    /// A scope-clause body that exports rows: drop the star-excluded
    /// imports, then compare — the caller's merge is over exported names
    /// only.
    StripImports(&'a HashSet<String>),
    /// A body driven by an enclosing row (a `WHEN` branch, a
    /// `COUNT`/`COLLECT` expression body) whose arms are a UNION: each
    /// arm keeps the driving row's bindings only when it declares them
    /// itself, so the arms compare over the plan's declared shape
    /// ([`relate_planner::branch_arm_declared_columns`]) — a `RETURN *`
    /// arm carries the whole row at runtime but declares only its own
    /// names.
    DeclaredOnly(&'a Row),
    /// A scope-clause body whose result never reaches a caller: its arms
    /// are neither stripped nor compared, because their shape is
    /// arbitrary.
    Uncompared,
}

impl ArmColumns<'_> {
    /// The one arm transform: strip when the policy says so, and hand the
    /// compare-vs-no-compare choice to the fold's merge (which aligns
    /// against its own accumulator).
    fn apply(
        self,
        result: QueryResult,
        clauses: &[Clause],
    ) -> Result<(QueryResult, super::super::union::Align)> {
        Ok(match self {
            Self::DeclaredOnly(row) => (
                strip_undeclared_scope_columns(result, row, clauses)?,
                super::super::union::Align::Compare,
            ),
            Self::StripImports(imports) => (
                strip_import_columns(result, imports),
                super::super::union::Align::Compare,
            ),
            Self::AsProduced => (result, super::super::union::Align::Compare),
            Self::Uncompared => (result, super::super::union::Align::Uncompared),
        })
    }
}

/// One arm policy for the whole stage: the caller's base arm choice
/// ([`ArmColumns`]) refined with the stage's three facts — its import
/// set, whether it projects rows, and whether a NEXT stage consumes its
/// output — read off the `query` here, so no caller hands booleans. A
/// scope body that projects rows strips its star-excluded imports and
/// compares; one whose result never reaches a caller neither strips nor
/// compares. A scope-clause body whose parts all project no statement
/// rows has no export shape the caller sees — `call_subquery_row`
/// short-circuits a unit body to the outer row — so its UNION arms'
/// arbitrary row-derived columns are never compared. That holds only for
/// the body's FINAL stage: a `NEXT` stage seeds from these rows
/// (`next_seeds`), which requires a rectangular result, so the arms must
/// agree there (a mismatch is the typed `UNION requires same columns`
/// error, never a non-rectangular fold) — the LABS-712 unit-body case
/// decided in its own arm, not inline in the seeded core. The naked
/// `CALL { … }` and conditional callers keep their historical
/// comparison.
fn union_arm_policy<'a>(
    query: &Query,
    imports: Option<&'a HashSet<String>>,
    arms: ArmColumns<'a>,
) -> ArmColumns<'a> {
    match imports {
        None => match arms {
            ArmColumns::DeclaredOnly(row) if query.parts.len() > 1 => ArmColumns::DeclaredOnly(row),
            // The refined variants are never a caller's base (they arise
            // only under a scope clause's imports); the naked body's rule
            // is the as-produced comparison regardless.
            ArmColumns::DeclaredOnly(_)
            | ArmColumns::AsProduced
            | ArmColumns::StripImports(_)
            | ArmColumns::Uncompared => ArmColumns::AsProduced,
        },
        Some(imported) if stage_projects_rows(&query.parts) => ArmColumns::StripImports(imported),
        Some(_) if query.next.is_some() => ArmColumns::AsProduced,
        Some(_) => ArmColumns::Uncompared,
    }
}

/// How a body's rows and columns are scoped — the one prepared entry the
/// seeded core runs a body under: the importing scope its bindings stay
/// visible from ([`BodyScope`]), the VALUE definitions in force around it
/// (`None` when the caller carries none), and the UNION arms' column
/// policy ([`ArmColumns`]). One value, so the core's callers and its own
/// NEXT-stage recursion never hand-assemble the triple.
#[derive(Clone, Copy)]
pub(super) struct BodyEntry<'a> {
    pub(super) scope: BodyScope<'a>,
    pub(super) values: Option<&'a ExecScope>,
    pub(super) arms: ArmColumns<'a>,
}

/// [`execute_query_scoped`]'s multi-seed core: arbitrary derived `seeds`
/// and the optionally distinct importing scope. Private to this module's
/// NEXT-stage recursion (the only caller whose seeds diverge from the
/// scope) and [`execute_query_seeded`]'s unscoped form — fold the parts,
/// then seed the next stage.
pub(super) fn execute_query_seeded_in_scope(
    graph: &ExecGraph<'_>,
    query: &Query,
    params: &BTreeMap<String, Value>,
    mut seeds: Vec<Row>,
    qctx: QueryCtx<'_>,
    entry: BodyEntry<'_>,
) -> Result<QueryResult> {
    let mut stage_values = entry.values.cloned().unwrap_or_default();
    // The stage entry rides the same ladder half every part entry does
    // ([`ExecScope::under`] in the scope module): the stage's VALUE
    // definitions evaluate over the entry's own values with the
    // importing scope's row beneath them — the stage scope itself never
    // adopts the imports, so a naked arm's seeds stay restricted to what
    // that arm imports.
    stage_values.enter_defs(
        graph,
        entry.scope.scope_row(),
        &query.value_defs,
        params,
        &mut seeds,
    )?;
    let mut fold =
        super::super::union::UnionFold::new(super::super::union::union_mode(&query.union_all)?);
    let part_count = query.parts.len();
    let arm_policy = union_arm_policy(query, entry.scope.imports(), entry.arms);
    let can_parallel_arms = super::super::union::arms_run_parallel(
        graph,
        query,
        &stage_values,
        &seeds,
        entry.scope.scope_row(),
    );
    let parallel_results = if can_parallel_arms {
        let query_text = qctx.query_text;
        let principal = qctx.principal;
        let graph_work = graph
            .base()
            .approx_node_count()
            .saturating_add(graph.base().pattern_all_rel_rows());
        super::super::union::try_run_union_arms_parallel(
            ExecCtx::new(graph, params).with_principal(principal),
            part_count,
            graph_work,
            |worker_ctx, part_idx| {
                let worker_qctx = QueryCtx::new(query_text).with_principal(principal);
                let part = &query.parts[part_idx];
                let part_seeds = seeds.clone();
                let (rows, last) = run_nested_clauses(
                    worker_ctx.graph,
                    &part.clauses,
                    worker_ctx.params,
                    part_seeds,
                    worker_qctx,
                    Scope::None,
                )?;
                Ok(match last {
                    Some(result) => result,
                    None => rows_as_result(worker_ctx.graph, &rows),
                })
            },
        )?
    } else {
        None
    };
    if let Some(results) = parallel_results {
        for _ in 0..part_count {
            graph.nested_evals().tick()?;
        }
        for (part, result) in query.parts.iter().zip(results) {
            let (result, align) = arm_policy.apply(result, &part.clauses)?;
            fold.merge(result, align)?;
        }
    } else {
        for (part_index, part) in query.parts.iter().enumerate() {
            // The naked `CALL` arm's one derivation: its import row and
            // the seed that carries it come out of the same match on the
            // body's form — never an `Option<Row>` mode flag asked three
            // times in the loop.
            let (mut part_seeds, naked_imports) = match entry.scope {
                BodyScope::NakedCall(seed) => {
                    let row = naked_import_row(std::iter::once(part), seed)?;
                    let mut r = row.clone();
                    stage_values.carry_into(std::slice::from_mut(&mut r));
                    (vec![r], Some(row))
                }
                _ => (
                    if part_index + 1 == part_count {
                        std::mem::take(&mut seeds)
                    } else {
                        seeds.clone()
                    },
                    None,
                ),
            };
            // The importing scope row the part's definitions evaluate
            // over: the naked arm's own restriction, every other form's
            // whole scope row — resolved once, from the same match's
            // answer.
            let imports = naked_imports
                .as_ref()
                .unwrap_or_else(|| entry.scope.scope_row());
            // With no VALUE definitions, no stage bindings and no inherited
            // stage columns in force the part needs no owned scope: there is
            // nothing but the imports row to carry, so borrowing it is the
            // whole scope — no clone, no drop. `ExecScope::under` would only
            // clone the (empty) stage scope and adopt the imports into that
            // clone, and its `enter_defs` is a no-op over empty defs, so the
            // seeds are untouched either way. VALUE definitions (the
            // stage's or the part's), stage bindings, or `NEXT` columns still
            // build the owned scope they advance.
            let owned_scope = if stage_values.value_names().is_empty()
                && stage_values.bindings().is_empty()
                && stage_values.seed_columns().is_empty()
                && part.value_defs.is_empty()
            {
                None
            } else {
                Some(ExecScope::under(
                    graph,
                    &stage_values,
                    imports,
                    &part.value_defs,
                    params,
                    &mut part_seeds,
                )?)
            };
            let part_scope = match &owned_scope {
                Some(owned) => Scope::Values(owned),
                None if imports.is_empty() => Scope::None,
                None => Scope::Imports(imports),
            };
            let clauses = match SeedShape::of(&part_seeds) {
                SeedShape::Bound(seed) => {
                    resolve_seed_names(ExecCtx::new(graph, params), &part.clauses, seed)
                }
                SeedShape::Whole | SeedShape::Other => Cow::Borrowed(&part.clauses[..]),
            };
            let (rows, last) =
                run_nested_clauses(graph, &clauses, params, part_seeds, qctx, part_scope)?;
            let result = match last {
                Some(result) => result,
                None => rows_as_result(graph, &rows),
            };
            let (result, align) = arm_policy.apply(result, &part.clauses)?;
            fold.merge(result, align)?;
        }
    }
    let result = fold.finish();
    if let Some(next) = query.next.as_deref() {
        let mut next_rows = next_seeds(&result, query.parts.iter().map(|p| p.clauses.as_slice()));
        let next_values = stage_values.for_next_stage(&result.columns);
        next_values.carry_into(&mut next_rows);
        carry_scope_bindings(&mut next_rows, entry.scope.scope_row());
        let next_scope = match entry.scope {
            BodyScope::NakedCall(seed) => BodyScope::RowScope(seed),
            other => other,
        };
        execute_query_seeded_in_scope(
            graph,
            next,
            params,
            next_rows,
            qctx,
            BodyEntry {
                scope: next_scope,
                values: Some(&next_values),
                arms: entry.arms,
            },
        )
    } else {
        Ok(result)
    }
}

/// Drop one UNION arm's imported columns — names *and* row values — the
/// runtime half of the import rule. A row-derived arm result
/// (`rows_as_result`) carries every binding of the row, the body's imports
/// among them, while the exported shape excludes them; without this the
/// fold compares unlike shapes and the caller's merge would see columns it
/// must ignore anyway. NEXT-carried names are not imports, so they stay
/// exported (CIP-213).
fn strip_import_columns(mut result: QueryResult, imported: &HashSet<String>) -> QueryResult {
    let keep: Vec<usize> = result
        .columns
        .iter()
        .enumerate()
        .filter(|(_, name)| !imported.contains(name.as_str()))
        .map(|(index, _)| index)
        .collect();
    if keep.len() == result.columns.len() {
        return result;
    }
    result.columns = keep
        .iter()
        .map(|&index| result.columns[index].clone())
        .collect();
    result.rows = result
        .rows
        .iter()
        .map(|row| keep.iter().map(|&index| row[index].clone()).collect())
        .collect();
    result
}

/// Drop one `WHEN` branch UNION arm's columns that are bindings of the
/// driving row but not names the arm declares: the runtime half of the
/// planner's empty-seed arm shape, so `CALL (*) { … } RETURN *` beside
/// `RETURN 6 AS x` compares as `x` against `x`.
fn strip_undeclared_scope_columns(
    result: QueryResult,
    scope: &Row,
    clauses: &[relate_ir::Clause],
) -> Result<QueryResult> {
    let declared = relate_planner::branch_arm_declared_columns(clauses)?;
    let inherited: HashSet<String> = scope
        .keys()
        .filter(|name| !declared.contains(name))
        .cloned()
        .collect();
    Ok(strip_import_columns(result, &inherited))
}
