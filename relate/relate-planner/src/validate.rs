//! Clause-level semantic validation: the per-clause dispatch and free
//! refusal helpers checked against [`Scope`] before a plan is built.
//! Scope and `VALUE` state transitions live in [`scope`]; the `NEXT`-chain
//! driver and its seed in [`chain`]; the 42I25 write-classification family
//! in [`write`].

use std::collections::HashSet;

use relate_core::{Error, Result};
use relate_ir::{Clause, Query};
use relate_names::SmallName;

use crate::binding::{Env, EnvBridge};

pub(crate) mod chain;
mod clause;
mod conditional;
pub(crate) mod in_transactions;
pub(crate) mod safe_mode;
mod scope;
mod subquery;
pub(crate) mod write;

use clause::*;
pub(crate) use scope::{Scope, StageOutputs, TrackedEnv, ValueFacts};
use subquery::*;
use write::{ClausePosition, WriteHistory};

/// The admission question every binding list asks — may `name` bind
/// here: no scope binding already carries it, and no earlier binding of
/// the same list took it (`seen`). One modelled spelling for the VALUE
/// binding list, a CALL's YIELD names, and SEARCH score aliases, instead
/// of the fused `||` whose second operand mutates `seen` inside a
/// truthiness test.
fn name_is_admissible(env: &Env, seen: &mut HashSet<String>, name: &SmallName) -> bool {
    !env.contains_name(name) && name.with_str(|text| seen.insert(text.to_string()))
}

/// Refuse an empty query part — the rule every part validation opens
/// with. Live Neo4j reports an empty/whitespace-only statement as a
/// compile-time SyntaxError (42N45, unexpected end of input). The one
/// spelling, read by [`validate_clauses_with_env`] for one clause slice,
/// by the conditional arm-class pass for an arm body's whole final
/// stage (a `WHEN true THEN` with no body lowers to an empty part; that
/// pass runs ahead of the per-arm validation that used to be the first
/// to refuse it, so it refuses the empty shape itself, keeping the
/// 42N3A precedence for every non-empty arm), and by
/// [`refuse_empty_body`]'s whole-stage walk.
pub(crate) fn refuse_empty_part(clauses: &[Clause]) -> Result<()> {
    if clauses.is_empty() {
        return Err(Error::syntax(relate_ir::EMPTY_QUERY_PART));
    }
    Ok(())
}

/// Refuse a conditional arm body that lowered to an empty shape: any
/// part of the body's final stage whose clause list is empty (a
/// bodyless `THEN` lowers to exactly that, at any nesting depth — a
/// nested conditional's arm, a nested subquery call's conditional arm
/// the classification descends into). The arm-class pass folds the
/// final stage ahead of the per-arm validation that owns the
/// empty-part rule, so it refuses the empty shape itself through this
/// one spelling, at its own entry, for every body the descent visits.
/// The stage itself is never part-less — the front always pushes one
/// part, the body-descent kit's stage assert states it — so only the
/// clause lists are refused here.
pub(crate) fn refuse_empty_arm_body(query: &Query) -> Result<()> {
    for part in &query.final_stage().parts {
        refuse_empty_part(&part.clauses)?;
    }
    Ok(())
}

/// Refuse a body that lowered to (or was hand-built as) an empty shape:
/// a stage of its `NEXT` chain that carries no parts, or a part whose
/// clause list is empty — [`refuse_empty_part`]'s rule folded over the
/// whole body, every stage. Published for the executor's
/// expression-subquery seam (`nested_body`): a hand-built body that
/// bypasses validation meets the identical refusal there, ahead of any
/// fold that would reach the part invariant's expect
/// (`part_concluding_clause`'s). [`refuse_empty_arm_body`] is the
/// final-stage-only arm-class spelling of the same rule.
pub fn refuse_empty_body(query: &Query) -> Result<()> {
    let mut stage = Some(query);
    while let Some(current) = stage {
        if current.parts.is_empty() {
            return Err(Error::syntax(relate_ir::EMPTY_QUERY_PART));
        }
        for part in &current.parts {
            refuse_empty_part(&part.clauses)?;
        }
        stage = current.next.as_deref();
    }
    Ok(())
}

/// The DDL standalone rule, one named gate: a schema or
/// database-alteration command must stand alone — the block's one
/// substantive clause (a routing `USE` does not count,
/// [`crate::clause_kind::query_clause_count`]) in a block no VALUE
/// definitions enclose. The VALUE-enclosure fact is asked through the
/// feature's own vocabulary ([`ValueFacts::encloses_clause_list`], the
/// boundary's one composition answer, threaded by the scope): a VALUE
/// preamble composes every clause after it, so no clause of an enclosed
/// block stands alone — stated here, beside the count it joins, never
/// inlined into the shared clause-slice walk.
fn refuse_composed_ddl(clauses: &[Clause], substantive: usize, value: &ValueFacts) -> Result<()> {
    if clauses
        .iter()
        .any(crate::clause_kind::clause_is_ddl_command)
        && (substantive != 1 || value.encloses_clause_list())
    {
        return Err(Error::syntax(
            "InvalidClauseComposition: schema and database-alteration commands must be standalone clauses",
        ));
    }
    Ok(())
}

/// The clause-slice core of the stage driver's part validation
/// ([`chain::validate_part_with_env`]): a FOREACH body validates its
/// borrowed clauses through it without cloning them into an owned
/// `SingleQuery`. Returns the walk's 42I25 answer — the incoming
/// history folded with this list's own unbatched writes.
pub(crate) fn validate_clauses_with_env(
    clauses: &[Clause],
    mut scope: Scope,
    mut write_history: WriteHistory,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
) -> Result<(WriteHistory, Option<safe_mode::ProvEnv>)> {
    refuse_empty_part(clauses)?;
    let substantive = crate::clause_kind::query_clause_count(clauses);
    refuse_composed_ddl(clauses, substantive, &scope.value)?;
    let mut return_prov: Option<safe_mode::ProvEnv> = None;
    for (clause_index, c) in clauses.iter().enumerate() {
        let position = ClausePosition {
            clauses,
            index: clause_index,
            write_history,
        };
        if matches!(c, Clause::Return { .. } | Clause::Finish) && !position.is_terminal() {
            return Err(Error::syntax(format!(
                "InvalidClauseComposition: {} must terminate its query",
                crate::clause_kind::ir_clause_keyword(c)
            )));
        }
        match c {
            Clause::Catalog(command) => check_catalog_clause(&mut scope, command)?,
            Clause::Match { .. } => check_match_clause(&mut scope, is_write_procedure, c)?,
            Clause::Create { patterns, .. } => {
                check_create_clause(&mut scope, is_write_procedure, patterns)?
            }
            Clause::Merge {
                pattern,
                on_create,
                on_match,
                ..
            } => check_merge_clause(&mut scope, is_write_procedure, pattern, on_create, on_match)?,
            Clause::Call {
                name,
                args,
                yield_items,
                where_clause,
                ..
            } => check_call_clause(
                &mut scope,
                is_write_procedure,
                position,
                name,
                args,
                yield_items,
                where_clause.as_ref(),
            )?,
            Clause::Delete { expressions, .. } => {
                check_delete_clause(&scope, is_write_procedure, expressions)?
            }
            Clause::Set { items, .. } => check_set_clause(&scope, is_write_procedure, items)?,
            Clause::Remove { items, .. } => check_remove_clause(&scope, is_write_procedure, items)?,
            Clause::With { .. } => check_with_clause(&mut scope, is_write_procedure, c)?,
            Clause::Return { .. } => {
                return_prov = check_return_clause(&scope, is_write_procedure, c)?;
            }
            Clause::Unwind { expression, alias } => {
                check_unwind_clause(&mut scope, is_write_procedure, expression, alias)?
            }
            Clause::CreateIndex { .. } | Clause::DropIndex { .. } | Clause::ShowIndexes => {}
            Clause::Finish => {}
            Clause::LoadCsv { url, variable, .. } => {
                check_load_csv_clause(&mut scope, is_write_procedure, url, variable)?
            }
            Clause::CallSubquery {
                query,
                scope: call_scope,
                in_transactions,
                origin,
                ..
            } => check_call_subquery_clause(
                &mut scope,
                is_write_procedure,
                position,
                query,
                call_scope,
                in_transactions.as_ref(),
                origin,
            )?,
            Clause::Conditional { .. } => {
                check_conditional_clause(&mut scope, is_write_procedure, c)?
            }
            Clause::Foreach {
                variable,
                list,
                clauses: body,
                ..
            } => check_foreach_clause(&scope, is_write_procedure, variable, list, body)?,
            Clause::Use { graph } => check_use_clause(&scope, is_write_procedure, position, graph)?,
        }
        write_history = write_history.after(c, is_write_procedure);
    }
    Ok((write_history, return_prov.or(scope.safe_mode)))
}

/// The one spelling of the UNION joiner-uniformity rule: a query's part
/// boundaries are all `UNION` or all `UNION ALL`, never mixed. The stage
/// validator applies it to every planned stage; the executor's UNION fold
/// applies it again to bodies that are never stage-validated (`COUNT {}`
/// / `COLLECT {}` and conditional branch bodies), so a mixed chain there
/// fails with this typed error instead of reaching the fold.
pub fn check_union_joiners(union_all: &[bool]) -> Result<()> {
    match union_all.first() {
        Some(first) if union_all.iter().any(|a| a != first) => Err(Error::syntax(
            "InvalidClauseComposition: mixing UNION and UNION ALL",
        )),
        _ => Ok(()),
    }
}

/// The projection alias rule the `NEXT` tail, a conditional branch and a
/// `WITH` share, one spelling: an item with no `AS` must be canonically
/// named ([`relate_ir::canonical_name`]: a bare variable, `*`, or a map
/// projection over a variable — the shapes that name their own column,
/// so an unaliased `WITH n {.*}` passes exactly like `WITH n`); any
/// other expression needs its alias. Each site keeps its own text.
fn is_unaliased_expression(item: &relate_ir::Projection) -> bool {
    item.alias.is_none() && relate_ir::canonical_name(&item.expr).is_none()
}

/// The terminal-RETURN alias rule, one spelling over the one
/// terminal-`RETURN` enumeration ([`crate::names::terminal_query_return_items`]:
/// each part's terminal `RETURN` items, the conditional arm bodies'
/// final stages' included): every terminal item must name its
/// expression columns ([`is_unaliased_expression`], the shared
/// predicate; each caller keeps its own refusal text, the pattern the
/// predicate's own doc states). The `NEXT` tail and the conditional
/// branches are the two sites.
fn refuse_unaliased_terminal_returns(query: &Query, text: &str) -> Result<()> {
    if crate::names::terminal_query_return_items(query)
        .any(|(_, item)| is_unaliased_expression(item))
    {
        return Err(Error::syntax(text));
    }
    Ok(())
}

#[cfg(test)]
mod composition_tests;
#[cfg(test)]
mod subquery_scope_tests;
