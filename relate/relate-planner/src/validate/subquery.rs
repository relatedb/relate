//! The `CALL { … }` subquery clause: scope-clause imports, the
//! CALL-scope export rules (the star rule the chain driver invokes as its
//! per-stage hook, and the importing-WITH shape rule), and the 42I28 bare
//! redeclaration rule. The `CALL IN TRANSACTIONS` rules — the modifier
//! battery and the composition family — live in
//! [`super::in_transactions`]; the body's shadowing policy is
//! [`crate::expr_check`]'s, shared with every other subquery body.

use std::collections::HashSet;

use relate_core::{Error, Result};
use relate_ir::{
    CallScope, Clause, Expr, InTransactions, LeadingWith, Projection, Query, SingleQuery,
    ValueClause,
};
use relate_names::SmallName;

use crate::binding::{resolve_bound, Env, EnvBridge};
use crate::expr_text::expr_text;
use crate::names::{explicit_return_names, query_with_persistent_imports};

use super::chain::{validate_query_with_provenance, ConcludingScope, ScopeClause, StageSeed};
use super::in_transactions::{check_in_transactions_modifiers, contains_in_transactions};
use super::write::ClausePosition;
use super::{Scope, StageOutputs, TrackedEnv};

/// The environment a `CALL` body imports, paired with its safe-mode
/// provenance view: a scope clause declares its imports (undefined and
/// duplicate names rejected), while a naked or wildcard body imports the
/// whole row. Every import crosses the scope boundary as a plain value
/// ([`Binding::demoted_for_call`]): a group variable is a list inside the
/// body, and the quantified-predicate group rule stays scoped to the
/// pattern that bound it.
fn imported_scope(outer: &Scope, scope: &CallScope) -> Result<TrackedEnv> {
    let mut imported = match scope {
        relate_ir::CallScope::Vars(vars) => {
            let mut seen = HashSet::with_capacity(vars.len());
            let mut names = Vec::with_capacity(vars.len());
            for name in vars {
                let _ = resolve_bound(&outer.env, name)?;
                let text = name.to_string();
                if !seen.insert(text.clone()) {
                    return Err(Error::duplicate_variable(&text));
                }
                names.push(text);
            }
            outer.subset(names.iter().map(String::as_str), "outer binding")?
        }
        relate_ir::CallScope::None | relate_ir::CallScope::Wildcard => outer.tracked_clone(),
    };
    for binding in imported.env.values_mut() {
        *binding = binding.demoted_for_call();
    }
    Ok(imported)
}

/// The one "this importing WITH references the enclosing scope" fact:
/// any item pulls it in with `*` or references one of `names`
/// ([`relate_ir::references_any`]'s policy — comprehension-bound
/// identifiers do not count, and a subquery expression's correlated
/// references are internal to its own scope).
/// [`importing_with`]'s composition reads it behind both importing-WITH
/// rules.
fn with_references(outer: &LeadingWith<'_>, names: &HashSet<String>) -> bool {
    outer.items.iter().any(|item| match &item.expr {
        Expr::Star => true,
        other => relate_ir::references_any(other, names),
    })
}

/// The one "a leading importing WITH that references `names`" fact,
/// stated once: the part's leading `WITH`
/// ([`SingleQuery::leading_importing_with`]) when any item pulls the
/// enclosing scope in with `*` or references one of `names`
/// ([`with_references`]' policy). Both importing-WITH rules read this
/// one composition: the VALUE boundary's part probe (`.is_some()`) and
/// the 42I28 shape rule ([`reject_invalid_importing_with`], which
/// continues from the returned `WITH`).
fn importing_with<'a>(part: &'a SingleQuery, names: &HashSet<String>) -> Option<LeadingWith<'a>> {
    let with = part.leading_importing_with()?;
    with_references(&with, names).then_some(with)
}

/// Drop one definition list's binding names from a name set — the VALUE
/// boundary's one removal step, used for the body's own stage-level
/// definitions and each part's.
fn remove_value_bindings(names: &mut HashSet<String>, defs: &[ValueClause]) {
    for vc in defs {
        for binding in &vc.bindings {
            binding.name.with_str(|text| {
                names.remove(text);
            });
        }
    }
}

/// The VALUE boundary's closed-body fact: a naked `CALL { … }` body is
/// closed to the enclosing scope when VALUE definitions enclose the
/// call (`outer.value.encloses_clause_list()`) or the body itself carries any —
/// the boundary that both the importing-WITH refusal and the empty-env
/// substitution below read.
fn value_closed_body(outer: &Scope, scope: &CallScope, query: &Query) -> bool {
    !scope.has_scope_clause()
        && (outer.value.encloses_clause_list() || relate_ir::query_any_value_def(query))
}

/// The VALUE boundary's importing-WITH refusal: a closed body admits no
/// importing `WITH` in any part — a leading `WITH` that pulls the
/// enclosing scope in with `*` or a reference to an outer name, the
/// body's own VALUE definitions' spellings excepted (they name the
/// constants, not the enclosing row).
fn refuse_value_importing_with(outer: &Scope, query: &Query) -> Result<()> {
    let mut outer_names: HashSet<String> = outer.env.keys().cloned().collect();
    remove_value_bindings(&mut outer_names, &query.value_defs);
    for part in &query.parts {
        let mut part_outer = outer_names.clone();
        remove_value_bindings(&mut part_outer, &part.value_defs);
        if importing_with(part, &part_outer).is_some() {
            return Err(Error::syntax(
                "InvalidClauseComposition: VALUE cannot be combined with an importing WITH subquery call",
            ));
        }
    }
    Ok(())
}

/// How a `CALL { … }` body's exports update the enclosing scope, decided
/// once from the body's mode: a braced block replaces the outer row
/// (`advance_braced_call`), while a subquery call appends its exports
/// and optional `REPORT STATUS` map (`append_call_exports`).
enum CallExport {
    ReplaceOuter,
    AppendOuter,
}

/// Which boundary policy governs a `CALL { … }` body, decided once when
/// deriving its seed facts so both pre-walk import refusals and post-body
/// export application read one classification.
enum BodyMode {
    Braced,
    ValueClosed,
    Scoped,
}

impl BodyMode {
    fn export(&self) -> CallExport {
        match self {
            Self::Braced => CallExport::ReplaceOuter,
            Self::ValueClosed | Self::Scoped => CallExport::AppendOuter,
        }
    }
}

/// The `CALL` body's complete seed facts, derived without firing body-level
/// import refusals: the boundary mode, the scope clause (the single owner of
/// declared-scope excluded imports), the seed's incoming names, the
/// persistent imports, the imported bindings paired with their safe-mode
/// provenance, and the body's VALUE-enclosure state.
struct BodySeedFacts {
    mode: BodyMode,
    scope_clause: ScopeClause,
    seed_names: Vec<String>,
    persistent_imports: Vec<String>,
    imported: TrackedEnv,
    body_value: super::ValueFacts,
}

impl BodySeedFacts {
    /// Derive every seed fact for `origin` from the enclosing scope.
    fn for_origin(
        outer: &Scope,
        scope: &relate_ir::CallScope,
        query: &Query,
        origin: &relate_ir::CallOrigin,
    ) -> Result<Self> {
        let visible: Vec<String> = outer.env.keys().cloned().collect();
        if origin.is_braced_block() {
            let imported = imported_scope(outer, scope)?;
            Ok(Self::braced(outer, visible, imported))
        } else if value_closed_body(outer, scope, query) {
            Ok(Self::value_closed(outer))
        } else {
            let imported = imported_scope(outer, scope)?;
            Ok(Self::scoped(outer, scope, query, imported, &visible))
        }
    }

    fn braced(outer: &Scope, visible: Vec<String>, imported: TrackedEnv) -> Self {
        Self {
            mode: BodyMode::Braced,
            scope_clause: ScopeClause::None,
            seed_names: visible.clone(),
            persistent_imports: visible,
            imported,
            body_value: outer.value.inherit_enclosure(),
        }
    }

    /// A closed body (the VALUE boundary): starts with neither outer
    /// bindings nor incoming names; pre-walk refusal rejects any importing
    /// `WITH` in `check_call_subquery_clause`.
    fn value_closed(outer: &Scope) -> Self {
        Self {
            mode: BodyMode::ValueClosed,
            scope_clause: ScopeClause::None,
            seed_names: Vec::new(),
            persistent_imports: Vec::new(),
            imported: outer.empty_tracked(),
            body_value: outer.value.inherit_enclosure(),
        }
    }

    /// A scoped or naked subquery body: carries the demoted enclosing
    /// bindings and the per-scope incoming names
    /// ([`relate_ir::CallScope::body_incoming_names`], the same fact the
    /// executor's export-column derivation reads).
    fn scoped(
        outer: &Scope,
        scope: &relate_ir::CallScope,
        query: &Query,
        imported: TrackedEnv,
        visible: &[String],
    ) -> Self {
        let incoming = scope.body_incoming_names(&query.parts, visible);
        let (scope_clause, persistent_imports) = ScopeClause::from_call_scope(scope, &incoming);
        Self {
            mode: BodyMode::Scoped,
            scope_clause,
            seed_names: incoming,
            persistent_imports,
            imported,
            body_value: outer.value.inherit_enclosure(),
        }
    }

    /// Hand the body's seed facts to the chain driver alongside the
    /// chosen post-body export mode.
    fn into_stage_seed(self) -> (StageSeed, CallExport) {
        let export = self.mode.export();
        (
            StageSeed::body(
                self.scope_clause,
                self.imported.env,
                self.seed_names,
                self.body_value,
                self.imported.prov,
            ),
            export,
        )
    }
}

/// Run the body-level import refusals required by `facts.mode` before walking
/// the `CALL { … }` body.
fn refuse_invalid_body_imports(outer: &Scope, query: &Query, facts: &BodySeedFacts) -> Result<()> {
    match facts.mode {
        BodyMode::Braced => Ok(()),
        BodyMode::ValueClosed => refuse_value_importing_with(outer, query),
        BodyMode::Scoped => {
            crate::expr_check::shadowing::reject_shadowing_projections(
                query,
                &facts.persistent_imports,
            )?;
            if !facts.scope_clause.is_declared() {
                let imported_names: HashSet<String> = facts.imported.env.keys().cloned().collect();
                for part in &query.parts {
                    reject_invalid_importing_with(part, &imported_names)?;
                }
            }
            Ok(())
        }
    }
}

/// Append a validated subquery `CALL { … }` body's exports to the enclosing
/// scope: refuse explicit re-export of excluded scope-clause imports, check
/// post-call name collisions, then seat the exports and optional
/// `REPORT STATUS` map.
fn append_call_exports(
    outer: &mut Scope,
    excluded_imports: &HashSet<String>,
    outputs: StageOutputs,
    scoped_query: &Query,
    status_name: Option<&SmallName>,
) -> Result<()> {
    if let Some(name) = explicit_return_names(scoped_query)
        .into_iter()
        .find(|name| excluded_imports.contains(name))
    {
        return Err(Error::duplicate_variable(&name));
    }
    let output_names = outputs.names();
    reject_post_call_collisions(&outer.env, &output_names, status_name)?;
    outer.advance_call_outputs(outputs, status_name)
}

/// The `CALL { … }` subquery clause checker. The clause's
/// [`ClausePosition`] carries the 42I25 write history reaching it — the
/// chain's incoming fact (an unbatched write in an earlier `NEXT` stage)
/// folded with this part's own earlier unbatched writes, the one answer
/// the clause-validation walk accumulates — plus the part position the
/// `IN TRANSACTIONS` modifier battery reads. The typed variant
/// parameters are the module's convention — the caller destructures the
/// arm it already matched — so the variant is proven once, at the match.
pub(super) fn check_call_subquery_clause(
    outer: &mut Scope,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
    position: ClausePosition<'_>,
    query: &Query,
    scope: &CallScope,
    in_transactions: Option<&InTransactions>,
    origin: &relate_ir::CallOrigin,
) -> Result<()> {
    if contains_in_transactions(query) {
        return Err(Error::syntax(
            "NestedCallInTransactions: CALL IN TRANSACTIONS cannot be nested",
        ));
    }
    if in_transactions.is_some() {
        if let Some(site) = position.write_history.unbatched_write_behind() {
            return Err(site.write_before_call_in_transactions());
        }
    }
    let facts = BodySeedFacts::for_origin(outer, scope, query, origin)?;
    refuse_invalid_body_imports(outer, query, &facts)?;
    let scoped_query = query_with_persistent_imports(query, &facts.persistent_imports);
    let excluded_imports = facts.scope_clause.excluded_imports().clone();
    let (seed, export) = facts.into_stage_seed();
    let outputs = validate_query_with_provenance(
        &scoped_query,
        seed,
        is_write_procedure,
        ConcludingScope::Body,
    )?;
    let status_name = if let Some(tx) = in_transactions {
        check_in_transactions_modifiers(tx, outer, is_write_procedure, position)?;
        tx.report_status.as_ref()
    } else {
        None
    };
    match export {
        CallExport::ReplaceOuter => outer.advance_braced_call(outputs),
        CallExport::AppendOuter => append_call_exports(
            outer,
            &excluded_imports,
            outputs,
            &scoped_query,
            status_name,
        ),
    }
}

/// The one post-CALL collision policy, over the whole name space the clause
/// inserts: the body's exported columns and `REPORT STATUS`'s variable.
///
/// Every name must be fresh against the enclosing scope, and a status
/// variable may not repeat a body export (which would otherwise overwrite
/// the status binding's `Binding::Map`).
fn reject_post_call_collisions(
    env: &Env,
    exports: &[String],
    status: Option<&SmallName>,
) -> Result<()> {
    if let Some(bound) = exports.iter().find(|name| env.contains_key(name.as_str())) {
        return Err(Error::duplicate_variable(bound));
    }
    if let Some(status) = status {
        if status.with_str(|text| exports.iter().any(|name| name == text)) {
            return Err(status.with_str(Error::duplicate_variable));
        }
        if env.contains_name(status) {
            return Err(status.with_str(Error::duplicate_variable));
        }
    }
    Ok(())
}

/// One item of an importing WITH, classified once. `Import` is the legal
/// shape — `*`, or a direct reference to an outside variable (bare `a` or
/// identity alias `a AS a`, via [`Projection::imported_name`]); `Refused`
/// carries the text the 42I28 message quotes.
enum LeadingItem {
    Import,
    Refused(String),
}

fn classify_leading_item(item: &Projection, imported: &HashSet<String>) -> LeadingItem {
    if matches!(item.expr, Expr::Star)
        || item
            .imported_name()
            .is_some_and(|name| name.with_str(|text| imported.contains(text)))
    {
        return LeadingItem::Import;
    }
    let mut text = item
        .source_text
        .clone()
        .unwrap_or_else(|| expr_text(&item.expr));
    if let Some(alias) = &item.alias {
        text = format!("{text} AS {alias}");
    }
    LeadingItem::Refused(text)
}

/// 42I28: a CALL subquery body that opens with an *importing* WITH — one
/// whose items reference the enclosing scope (or pull it in with `*`) — may
/// consist only of direct references to outside variables (bare `a` or
/// identity alias `a AS a`), with no
/// `DISTINCT`/`ORDER BY`/`SKIP`/`LIMIT`/`WHERE` subclause ("Importing WITH
/// can consist only of direct references to outside variables").
/// A WITH that references nothing from the outer scope is an ordinary
/// projection and stays unrestricted (the "non-importing WITH at the start
/// of a subquery" scenarios). Live-verified against
/// neo4j:2026.09-enterprise; a `USE` clause may precede the WITH.
fn reject_invalid_importing_with(part: &SingleQuery, imported: &HashSet<String>) -> Result<()> {
    let Some(with) = importing_with(part, imported) else {
        return Ok(());
    };
    let items = with.items;
    let refuse = |what: &str| {
        Error::syntax(format!(
            "InvalidImportingWith: importing WITH can consist only of direct references to outside variables; '{what}' is not allowed"
        ))
    };
    let refused = items
        .iter()
        .map(|item| classify_leading_item(item, imported))
        .find_map(|item| match item {
            LeadingItem::Refused(text) => Some(text),
            LeadingItem::Import => None,
        });
    if let Some(text) = refused {
        return Err(refuse(&text));
    }
    let modifier = if with.distinct {
        Some("DISTINCT")
    } else if !with.order.is_empty() {
        Some("ORDER BY")
    } else if with.skip.is_some() {
        Some("SKIP")
    } else if with.limit.is_some() {
        Some("LIMIT")
    } else if with.where_clause.is_some() {
        Some("WHERE")
    } else {
        None
    };
    match modifier {
        Some(modifier) => Err(refuse(modifier)),
        None => Ok(()),
    }
}

/// The scope-clause star rule for one stage of a `CALL { … }` body: every
/// UNION arm whose terminal `RETURN` carries a `*` must expand at least
/// one name that is not an import, and no arm may re-list an import as a
/// bare `WITH x`. This is the CALL-scope export policy the body checker
/// owns; the chain driver ([`super::chain`]) invokes it as its per-stage
/// hook, gated by the seed's carried scope-clause fact — so it runs once
/// per stage of the body's chain, never for a planned statement, and the
/// seed names the driver already carries feed it.
pub(super) fn validate_stage_star_rule(
    query: &Query,
    seed_names: &[String],
    excluded: &HashSet<String>,
) -> Result<()> {
    for part in &query.parts {
        let Some(Clause::Return { items, .. }) = part.clauses.last() else {
            continue;
        };
        if !items.iter().any(|item| matches!(item.expr, Expr::Star)) {
            continue;
        }
        check_bare_import_redeclaration(&part.clauses, excluded)?;
        // The star expands through the output-name fold, so every clause
        // kind a CALL-scope body can export (a `CALL … YIELD` included)
        // counts, not a hand-spelled subset. The star exclusion wants one
        // name that is not an import — an empty export set after the
        // exclusion is that failure.
        let expanded =
            crate::names::part_output_names(&part.clauses, seed_names.to_vec(), excluded)?;
        if expanded.is_empty() {
            return Err(Error::syntax(
                "NoVariablesInScope: RETURN * has no non-imported variables",
            ));
        }
    }
    Ok(())
}

/// Re-listing an imported variable as a bare `WITH x` — no other exported
/// name beside it and no `*` sibling — is the import-only redeclaration the
/// CALL-scope body rejects with `VariableAlreadyBound`. A `*` sibling
/// brings the body's own bindings along (`WITH *, x`), so it is not that
/// shape.
fn check_bare_import_redeclaration(clauses: &[Clause], imported: &HashSet<String>) -> Result<()> {
    for clause in clauses {
        let Clause::With { items, .. } = clause else {
            continue;
        };
        let has_star = items.iter().any(|item| matches!(item.expr, Expr::Star));
        let has_non_imported = items.iter().enumerate().any(|(index, item)| {
            !matches!(item.expr, Expr::Star) && !imported.contains(&item.output_name(index))
        });
        for (index, item) in items.iter().enumerate() {
            let name = item.output_name(index);
            if imported.contains(&name)
                && matches!(&item.expr, Expr::Variable(variable) if variable == name.as_str())
                && !has_non_imported
                && !has_star
            {
                return Err(Error::duplicate_variable(&name));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod safe_mode_subquery_tests {
    use super::super::chain::{validate_query_with_env, ConcludingScope, StageSeed};

    fn validate_safe_mode(cypher: &str) -> relate_core::Result<Vec<String>> {
        let ir = relate_front::parse_and_lower(cypher).expect("parse and lower");
        validate_query_with_env(
            &ir,
            StageSeed::statement_with_safe_mode(true),
            &mut |_| false,
            ConcludingScope::Judged,
        )
    }

    #[test]
    fn safe_mode_catalog_yield_in_and_around_call_subquery_plans_without_panicking() {
        for cypher in [
            "CALL () { SHOW FUNCTIONS YIELD name RETURN * } RETURN name",
            "SHOW INDEXES YIELD name CALL (name) { RETURN name AS idx } RETURN idx",
        ] {
            let cols = validate_safe_mode(cypher)
                .unwrap_or_else(|e| panic!("safe-mode validation failed for `{cypher}`: {e}"));
            assert_eq!(cols.len(), 1, "expected 1 output column for `{cypher}`");
        }
    }

    #[test]
    fn safe_mode_foreach_shadowing_outer_variable_keeps_outer_list_provenance() {
        // `n` in `FOREACH (n IN n | SET n.k = 1)` shadows the outer `[n]` binding:
        // the list expression must read the outer `n`'s provenance (narrowed by `WHERE`),
        // not fail or treat it as unguarded.
        validate_safe_mode(
            "MATCH (n) WHERE n.id = 1 WITH [n] AS n FOREACH (n IN n | SET n.k = 1) RETURN count(*) AS c",
        )
        .expect("narrowed outer list provenance should carry into shadowed FOREACH loop var");

        let err = validate_safe_mode(
            "MATCH (n) WITH [n] AS n FOREACH (n IN n | SET n.k = 1) RETURN count(*) AS c",
        )
        .expect_err("unbounded outer list provenance should be refused under safe mode");
        assert!(
            err.to_string().contains("SafeMode") || err.to_string().contains("safe"),
            "expected safe-mode refusal, got: {err}"
        );
    }

    #[test]
    fn safe_mode_non_return_stage_carries_unfiltered_provenance_across_next() {
        // A stage ending in a braced block or conditional clause has no
        // trailing `RETURN` of its own; its scope's provenance must still
        // flow into the `NEXT` stage so unfiltered bindings cannot bypass
        // safe mode.
        for cypher in [
            "{ MATCH (n) RETURN n } NEXT DELETE n",
            "WHEN true THEN { MATCH (n) RETURN n } ELSE { MATCH (n) RETURN n } NEXT DELETE n",
        ] {
            let err = validate_safe_mode(cypher).expect_err(
                "unfiltered binding from non-RETURN stage must be refused under safe mode",
            );
            assert!(
                err.to_string().contains("SafeMode") || err.to_string().contains("safe"),
                "expected safe-mode refusal for `{cypher}`, got: {err}"
            );
        }

        for cypher in [
            "{ MATCH (n) WHERE n.id = 1 RETURN n } NEXT DELETE n",
            "WHEN true THEN { MATCH (n) WHERE n.id = 1 RETURN n } ELSE { MATCH (n) WHERE n.id = 2 RETURN n } NEXT DELETE n",
        ] {
            validate_safe_mode(cypher).unwrap_or_else(|e| {
                panic!("narrowed binding from non-RETURN stage should pass safe mode for `{cypher}`: {e}")
            });
        }
    }
}
