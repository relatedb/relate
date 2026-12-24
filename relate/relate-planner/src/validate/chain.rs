//! The `NEXT`-chain validation driver: the seed one chain validates
//! from ([`StageSeed`], its named constructors the only ways to build
//! one), the stage driver, and the whole-chain walk both the planner's
//! entry and a `CALL { … }` body reach it through. Split from the
//! clause-validation walk so the chain policy has one home.

use std::collections::HashSet;

use relate_core::{Error, Result};
use relate_ir::{Clause, Expr, Query};

use crate::binding::Env;

use super::safe_mode::{join_prov_envs, ProvEnv};
use super::subquery::validate_stage_star_rule;
use super::write::WriteHistory;
use super::{Scope, StageOutputs};

/// The conclude rule's CE text — one spelling for both of the rule's
/// halves (the per-part feeding check, the concluding-subquery check),
/// so a correction can never leave one arm behind.
const CONCLUDE_REFUSAL: &str =
    "InvalidClauseComposition: query must conclude with RETURN, FINISH, an update, or a unit subquery";

/// Whether the conclude rule's subquery arm (REL8-2594) judges the
/// conclusion of the chain a [`validate_query_with_env`] walk validates
/// — stated once by each entry, never re-derived mid-chain:
///
/// - [`ConcludingScope::Judged`] — a planned statement's chain (each stage's
///   last part, whether followed by `NEXT` or final; live Neo4j refuses
///   "Query cannot conclude with CALL … a unit subquery call …") and a
///   `WHEN`/`ELSE` arm body's (its return/update discipline, the
///   arm-class round's live probes);
/// - [`ConcludingScope::Body`] — a `CALL { … }` body's chain:
///   upstream's acceptance corpus pins the opposite there — an
///   exporting call ending a body, and ending a `UNION` arm another
///   arm's `RETURN` follows — so the arm stands down for the body's
///   whole chain;
/// - [`ConcludingScope::Expression`] — an expression-subquery body's
///   chain (`EXISTS`/`COUNT`/`COLLECT`): the whole conclude rule stands
///   down, per-part feeding check and final arm alike — a pattern-only
///   body (`EXISTS { (n)-[:T]->(m) }`) or one concluding with a
///   subquery call is the expression's own shape, judged by the
///   expression's rules (the write/`FINISH` battery ran ahead of the
///   chain), never the statement conclusion discipline.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConcludingScope {
    Judged,
    Body,
    Expression,
}

impl ConcludingScope {
    /// Enforce the conclude rule for one part's last clause within a stage:
    /// - `Judged`: refuses feeding clauses on every part and result-returning,
    ///   unbatched `CALL { … }` on the stage's last part (every stage, whether
    ///   followed by `NEXT` or final).
    /// - `Body`: refuses feeding clauses on every part; exporting `CALL { … }`
    ///   stays legal inside a `CALL` body and on earlier `UNION` arms.
    /// - `Expression`: the conclude rule stands down.
    fn refuse_part_conclusion(
        self,
        last_clause: Option<&Clause>,
        is_last_part: bool,
    ) -> Result<()> {
        let Some(clause) = last_clause else {
            return Ok(());
        };
        let refused = match self {
            Self::Expression => false,
            Self::Body => crate::clause_kind::clause_feeds_stream(clause),
            Self::Judged => {
                crate::clause_kind::clause_feeds_stream(clause)
                    || (is_last_part && crate::clause_kind::clause_is_result_subquery(clause))
            }
        };
        if refused {
            return Err(Error::syntax(CONCLUDE_REFUSAL));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ScopeClause {
    None,
    Declared { excluded_imports: HashSet<String> },
}

impl ScopeClause {
    pub(crate) fn from_call_scope(
        scope: &relate_ir::CallScope,
        incoming: &[String],
    ) -> (Self, Vec<String>) {
        let persistent = crate::names::call_import_exclusions(scope, incoming);
        let clause = if scope.has_scope_clause() {
            Self::Declared {
                excluded_imports: persistent.iter().cloned().collect(),
            }
        } else {
            Self::None
        };
        (clause, persistent)
    }

    pub(crate) fn is_declared(&self) -> bool {
        matches!(self, Self::Declared { .. })
    }

    pub(crate) fn excluded_imports(&self) -> &HashSet<String> {
        match self {
            Self::None => crate::names::no_excluded_imports(),
            Self::Declared { excluded_imports } => excluded_imports,
        }
    }
}

/// The seed one whole `NEXT` chain (a planned statement, or a `CALL { … }`
/// body's own chain) validates from — the one spelling of it, shared by
/// the planner's entry ([`crate::plan::plan_checked`]) and the validate
/// layer's chain walk, so the chain facts have no second form.
pub(crate) struct StageSeed {
    pub(crate) scope: Scope,
    pub(crate) names: Vec<String>,
    pub(crate) scope_clause: ScopeClause,
    pub(crate) write_history: WriteHistory,
}

impl StageSeed {
    /// A fresh statement's seed: nothing inherited, nothing excluded, no
    /// write behind — the planner's entry, and nothing else.
    pub(crate) fn statement() -> Self {
        Self::statement_with_safe_mode(false)
    }

    pub(crate) fn statement_with_safe_mode(safe_mode: bool) -> Self {
        Self {
            scope: Scope::stage(
                Env::new(),
                crate::agg::Imports::new(),
                super::ValueFacts::Unenclosed,
                safe_mode.then(ProvEnv::new),
            ),
            names: Vec::new(),
            scope_clause: ScopeClause::None,
            write_history: WriteHistory::empty(),
        }
    }

    /// A `CALL { … }` body's seed: its [`ScopeClause`] (carrying the star-exclusion
    /// set iff a scope clause was declared), incoming scope (`env`), `RETURN *`
    /// expansion order (`names`), and initial [`super::ValueFacts`].
    pub(crate) fn body(
        scope_clause: ScopeClause,
        env: Env,
        names: Vec<String>,
        value: super::ValueFacts,
        safe_mode: Option<ProvEnv>,
    ) -> Self {
        let imports = env.keys().cloned().collect();
        Self {
            scope: Scope::stage(env, imports, value, safe_mode),
            names,
            scope_clause,
            write_history: WriteHistory::empty(),
        }
    }

    /// A `WHEN`/`ELSE` arm body's seed: the arm shares the enclosing
    /// scope wholesale — its chain starts fresh (no write behind), its
    /// own `RETURN *` expansion order is the same empty-seed derivation
    /// the arm's output names always used, no import exclusion, no scope
    /// clause — and the enclosing VALUE constants are the exception: they
    /// ride as the arm's aggregation imports, the arm body seeing the
    /// VALUE bindings the enclosing statement defined, their star
    /// exclusion carried with them. The branch shares the enclosing
    /// scope's bindings but is a fresh stage, never one of the enclosing
    /// scope's own imports.
    pub(crate) fn branch(outer: &Scope) -> Self {
        let imports = outer.value.const_names().cloned().collect();
        Self {
            scope: Scope::stage(
                outer.env.clone(),
                imports,
                outer.value.clone(),
                outer.safe_mode.clone(),
            ),
            ..Self::statement()
        }
    }

    /// An expression-subquery body's seed (`EXISTS`/`COUNT`/`COLLECT`):
    /// the body scope the expression checker already built (every outer
    /// name an import, the non-entity ones shadowable — a VALUE binding
    /// excepted), no scope clause, no import exclusion, no write behind
    /// — and no name seed: a body-level `RETURN *` expands what the body
    /// itself introduces, never the enclosing bindings it imports
    /// implicitly. The body's chain validates through the same driver a
    /// planned statement does, so the one chain-advance policy governs
    /// it.
    pub(crate) fn expression_body(scope: Scope) -> Self {
        Self {
            scope,
            ..Self::statement()
        }
    }

    /// The seed the `NEXT` stage validates from — the one chain-advance
    /// policy: the previous stage's exported columns plus this seed's
    /// inherited names (the chained statement keeps the imported names
    /// visible in *every* of its parts), the scope-clause fact, and
    /// `write_behind` — the previous stage's 42I25 answer. The VALUE
    /// facts advance with the chain through the one stage-advance transition
    /// ([`Scope::advance_next_stage`]): the stage's VALUE constants stay
    /// in `env` (visible to every later stage), and the star exclusion is
    /// re-derived as the VALUE constants the stage did not export by
    /// name — a later `RETURN *` expands to them again only when the
    /// stage exported them. `imports` carries over unchanged (REL8-2585):
    /// a `NEXT` stage's own exported columns join `env`/`names` to stay
    /// visible, but they are ordinary non-grouping variables, never
    /// aggregation imports — only the chain's original import set (empty
    /// for a statement, a `CALL` body's declared or whole-row imports)
    /// stays exempt from the grouping-key discipline in every later
    /// stage.
    pub(crate) fn successor(
        mut self,
        outputs: StageOutputs,
        write_behind: WriteHistory,
    ) -> Result<Self> {
        let exported = self.scope.advance_next_stage(outputs)?;
        for name in exported {
            crate::names::push_name(&mut self.names, name);
        }
        self.names
            .retain(|name| !self.scope.value.star_excludes(name));
        self.write_history = write_behind;
        Ok(self)
    }
}

/// What one validated stage hands its `NEXT` successor: its exported
/// columns (with safe-mode provenances when active) and the 42I25 write
/// history behind it — the seed's incoming fact folded with this stage's
/// own unbatched writes.
struct StageValidation {
    outputs: StageOutputs,
    write_behind: WriteHistory,
}

/// The nested-body entry: a body's own walk starts with no 42I25 history
/// (a batched subquery inside any body is another rule's — the nested
/// rejection, the expression-body write refusal, the FOREACH CALL
/// refusal), and its answer is this rule's business never — discarded
/// here, by name.
pub(crate) fn validate_nested_body(
    clauses: &[Clause],
    scope: Scope,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
) -> Result<()> {
    let _ = super::validate_clauses_with_env(
        clauses,
        scope,
        WriteHistory::empty(),
        is_write_procedure,
    )?;
    Ok(())
}

/// The stage-level validation driver: the structural composition rules one
/// planned stage must satisfy, its per-part semantic checks, and its output
/// columns (the UNION column-agreement check).
/// [`validate_query_with_env`] runs it once per stage of a chain — the
/// planner's entry ([`crate::plan::plan_checked`]) and a `CALL { … }`
/// body's walk both reach it through that driver, never directly.
///
/// Returns the [`StageValidation`] the stage hands its `NEXT` successor:
/// its output columns, and the 42I25 write history behind it — the
/// seed's incoming fact folded with this stage's own unbatched writes.
/// The stage's parts are parallel `UNION` arms — each validates from the
/// same incoming fact, and their answers fold into the successor's.
fn validate_stage_with_env(
    query: &Query,
    seed: &StageSeed,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
    concluding: ConcludingScope,
) -> Result<StageValidation> {
    // No empty-`parts` arm: a `Query` invariantly carries at least one
    // part (the IR's own invariant — the shared body-descent skeleton's
    // `assert` states it, ADR-0740), so the walk below reads `query.parts`
    // unconditionally; a part with no clauses at all is the clause walk's
    // own 42N45 refusal, one spelling for the whole family.
    if !query.union_all.is_empty() {
        super::check_union_joiners(&query.union_all)?;
        if let Some(offender) = query
            .parts
            .iter()
            .flat_map(|p| p.clauses.iter())
            .find(|c| crate::clause_kind::clause_cannot_join_union(c))
        {
            return Err(Error::syntax(format!(
                "InvalidClauseComposition: {} cannot be used with UNION",
                crate::clause_kind::ir_clause_keyword(offender)
            )));
        }
    }
    let mut write_behind = WriteHistory::empty();
    let mut stage_prov: Option<ProvEnv> = seed.scope.safe_mode.as_ref().map(|_| ProvEnv::new());
    let last_part_idx = query.parts.len() - 1;
    for (part_idx, part) in query.parts.iter().enumerate() {
        let mut part_scope = seed.scope.clone();
        part_scope.advance_value_defs(&part.value_defs, is_write_procedure)?;
        let (part_writes, part_prov) = super::validate_clauses_with_env(
            &part.clauses,
            part_scope,
            seed.write_history,
            is_write_procedure,
        )?;
        write_behind = write_behind.union(part_writes);
        if let (Some(acc), Some(p)) = (&mut stage_prov, part_prov) {
            join_prov_envs(acc, p);
        }
        concluding.refuse_part_conclusion(part.clauses.last(), part_idx == last_part_idx)?;
    }
    // This stage's output columns, computed from the unrewritten parts. The
    // stage's own incoming scope seeds the computation: a bare `RETURN *`
    // stage projects exactly the variables passed through the previous
    // `NEXT`, so an empty seed here would drop them. The
    // exclusion set is the scope-clause import exclusion: a scope-clause
    // body's imports are in scope but a star must not re-expand them
    // (and every UNION arm must agree on that shape).
    let output_names = crate::names::parts_output_names(
        &query.parts,
        seed.names.clone(),
        seed.scope_clause.excluded_imports(),
    )?;
    Ok(StageValidation {
        outputs: StageOutputs::from_stage(output_names, stage_prov)?,
        write_behind,
    })
}

/// The whole-`NEXT`-chain validation driver: one stage through
/// [`validate_stage_with_env`], then the same walk over the stage's
/// successor with the seed its predecessor's answer derives — the one
/// seeding policy for a chain, shared by the planner's entry
/// ([`crate::plan::plan_checked`]) and by a `CALL { … }` body's own walk
/// (the caller that holds a query it will not plan, so validation never
/// re-enters the planner). `concluding` states, once per chain, whether
/// the conclude rule's subquery arm judges this chain's final clause
/// ([`ConcludingScope`]'s vocabulary). Returns the final stage's output
/// columns — the query's export set.
///
/// The seed's `names` and `excluded_imports` are the pair
/// [`crate::names::call_import_exclusions`] derives — its doc owns the invariant
/// (the seed is the caller-derived incoming names a body-level `RETURN *`
/// expands; the exclusion set is the scope clause's imports, empty for a
/// naked body) — and this walk threads them through the chain, whose
/// later stages still see the same imports.
pub(crate) fn validate_query_with_env(
    query: &Query,
    seed: StageSeed,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
    concluding: ConcludingScope,
) -> Result<Vec<String>> {
    validate_query_with_provenance(query, seed, is_write_procedure, concluding)
        .map(StageOutputs::into_names)
}

pub(crate) fn validate_query_with_provenance(
    query: &Query,
    mut seed: StageSeed,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
    concluding: ConcludingScope,
) -> Result<StageOutputs> {
    seed.scope
        .advance_value_defs(&query.value_defs, is_write_procedure)?;
    let StageValidation {
        outputs,
        write_behind,
    } = validate_stage_with_env(query, &seed, is_write_procedure, concluding)?;
    if let ScopeClause::Declared { excluded_imports } = &seed.scope_clause {
        validate_stage_star_rule(query, &seed.names, excluded_imports)?;
    }
    match query.next.as_deref() {
        Some(next) => {
            super::refuse_unaliased_terminal_returns(
                query,
                "NoExpressionAlias: expression in RETURN followed by NEXT must use AS",
            )?;
            refuse_value_const_rebind_before_next(query, &seed.scope.value)?;
            validate_query_with_provenance(
                next,
                seed.successor(outputs, write_behind)?,
                is_write_procedure,
                concluding,
            )
        }
        None => Ok(outputs),
    }
}

/// The `NEXT` tail's VALUE-constant rebind rule: every terminal `RETURN`
/// item of the stage about to hand its successor the scope — the one
/// enumeration [`crate::names::terminal_query_return_items`] spells,
/// conditional arm tails included — may re-export a VALUE constant only
/// as the constant's own pass-through spelling
/// ([`crate::binding::refuse_value_const_rebind`], the rule's one
/// spelling, shared with the `WITH` projection boundary, which answers
/// `Ok(())` for an empty constant set itself).
pub(crate) fn refuse_value_const_rebind_before_next(
    query: &Query,
    value: &super::ValueFacts,
) -> Result<()> {
    for (index, item) in crate::names::terminal_query_return_items(query) {
        if matches!(item.expr, Expr::Star) {
            continue;
        }
        crate::binding::refuse_value_const_rebind(value, &item.output_name(index), &item.expr)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use relate_ir::CallScope;
    use relate_names::SmallName;

    #[test]
    fn scope_clause_from_call_scope_models_presence_and_exclusions() {
        let incoming = vec!["a".to_string(), "b".to_string()];
        let (none, none_persistent) = ScopeClause::from_call_scope(&CallScope::None, &incoming);
        assert_eq!(none, ScopeClause::None);
        assert!(none.excluded_imports().is_empty());
        assert!(none_persistent.is_empty());

        let (declared, declared_persistent) = ScopeClause::from_call_scope(
            &CallScope::Vars(vec![SmallName::from_name("a")]),
            &incoming,
        );
        assert_eq!(
            declared,
            ScopeClause::Declared {
                excluded_imports: incoming.iter().cloned().collect(),
            }
        );
        assert_eq!(declared_persistent, incoming);
        assert!(declared.excluded_imports().contains("a"));

        let (wildcard, _) = ScopeClause::from_call_scope(&CallScope::Wildcard, &incoming);
        assert!(matches!(wildcard, ScopeClause::Declared { .. }));
    }

    #[test]
    fn stage_seed_statement_and_body_preserve_scope_clause_across_successor() {
        let stmt = StageSeed::statement();
        assert_eq!(stmt.scope_clause, ScopeClause::None);
        assert!(!stmt.scope.value.encloses_clause_list());

        let mut env = Env::new();
        env.insert("a".to_string(), crate::binding::Binding::Value);
        let declared = ScopeClause::Declared {
            excluded_imports: ["a".to_string()].into_iter().collect(),
        };
        let mut value = crate::validate::ValueFacts::Unenclosed;
        value.enclose();
        let body = StageSeed::body(declared.clone(), env, vec!["a".to_string()], value, None);
        assert_eq!(body.scope_clause, declared);
        assert!(body.scope.value.encloses_clause_list());

        let next = body
            .successor(
                StageOutputs::Untracked(vec!["x".to_string()]),
                WriteHistory::empty(),
            )
            .expect("untracked seed accepts untracked stage outputs");
        assert_eq!(next.scope_clause, declared);
        assert!(next.scope.value.encloses_clause_list());
    }
}
