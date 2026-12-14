//! Clause-level semantic validation: the per-clause scope and composition
//! rules checked against the binding environment before a plan is built.
//! The `NEXT`-chain driver and its seed live in [`chain`]; the 42I25
//! write-classification family in [`write`].

use std::collections::HashSet;

use relate_core::{Error, Result};
use relate_ir::{Clause, Expr, Query, SubqueryOrigin, ValueClause};
use relate_names::SmallName;

use crate::binding::{resolve_bound, Binding, Env, EnvBridge};
use crate::expr_check::{check_expr, ExprCtx};

pub(crate) mod chain;
mod clause;
mod conditional;
pub(crate) mod in_transactions;
mod subquery;
pub(crate) mod write;

use clause::*;
use subquery::*;
use write::{ClausePosition, WriteHistory};

/// The VALUE facts one validation scope carries, as one value: the VALUE
/// constants in force (`consts`, the names the scope's VALUE definitions
/// bound — their binding kinds live in the scope's `env`, the one
/// carrier, re-seated by [`Scope::advance_projection`]), the names a `*`
/// never expands to (`star_excluded`, always a subset of `consts`), and
/// whether VALUE definitions enclose the scope at all (`enclosing`).
/// Grouped so the three travel as one fact and advance through one
/// transition ([`Scope::advance_projection`]) instead of three
/// hand-maintained parallel sets.
#[derive(Clone, Default)]
pub(crate) struct ValueFacts {
    pub(crate) consts: HashSet<String>,
    pub(crate) star_excluded: HashSet<String>,
    pub(crate) enclosing: bool,
}

impl ValueFacts {
    /// Whether a VALUE preamble encloses the block a clause list belongs
    /// to — the VALUE boundary's composition fact in the feature's own
    /// vocabulary: an enclosed block composes every clause after its
    /// preamble, so no clause of it stands alone. The DDL composition
    /// gate ([`refuse_composed_ddl`]) and the CALL-body seed ask the
    /// boundary through this accessor, never the raw flag.
    pub(crate) fn encloses_clause_list(&self) -> bool {
        self.enclosing
    }
}

/// The one body-shadowable rule both body scopes apply: the base is the
/// caller's (an expression body's imported non-entity names —
/// [`crate::binding::shadowable_imports`]; a FOREACH body's whole
/// enclosing scope, whose CREATE/MERGE declarations may re-bind entity
/// names), and the VALUE exception is stated once here — a name the
/// scope's VALUE constants holds is never shadowable by a nested body's
/// own declarations, its definition's spelling owns the name for the
/// whole body.
fn without_value_consts(
    mut shadowable: HashSet<String>,
    consts: &HashSet<String>,
) -> HashSet<String> {
    shadowable.retain(|name| !consts.contains(name));
    shadowable
}

/// The scope one validation pass runs over. The parts travel together
/// because every boundary derives them from *one* fact — what the body
/// may see — and passing them as parallel arguments let a call site pair
/// the wrong import or shadowable set with an environment. Each boundary
/// has a named constructor.
///
/// Walk state is not scope state: the 42I25 write history a validation
/// walk accumulates is the walk's own ([`WriteHistory`], threaded by the
/// clause and stage loops), never a field here.
#[derive(Clone)]
pub(crate) struct Scope {
    pub(crate) env: Env,
    pub(crate) imports: crate::agg::Imports,
    pub(crate) shadowable: HashSet<String>,
    pub(crate) value: ValueFacts,
}

impl Scope {
    /// A plain stage: `imports` is the caller's own carried import set —
    /// a statement chain's is empty at every stage, a `CALL { … }` body's
    /// is its declared (or whole-row) imports, fixed at the body's seed
    /// and threaded unchanged through its own `NEXT` stages
    /// ([`chain::StageSeed::imports`]'s doc). Nothing is shadowable (a
    /// same-scope rebinding is a type conflict). The VALUE facts ride
    /// with it as one value.
    pub(crate) fn stage(env: Env, imports: crate::agg::Imports, value: ValueFacts) -> Self {
        Self {
            env,
            imports,
            shadowable: HashSet::new(),
            value,
        }
    }

    /// An expression-subquery body (`EXISTS`/`COUNT`/`COLLECT`): every outer
    /// name is an import, and the non-entity ones are shadowable — a VALUE
    /// binding excepted, by [`without_value_consts`]' one rule.
    pub(crate) fn expression_body(env: Env, value: ValueFacts) -> Self {
        let imports = env.keys().cloned().collect();
        let shadowable =
            without_value_consts(crate::binding::shadowable_imports(&env), &value.consts);
        Self {
            env,
            imports,
            shadowable,
            value,
        }
    }

    /// The body ADR-0685's comprehension lowering synthesizes: every
    /// outer name is an import, as in [`Self::expression_body`], but none
    /// is shadowable — an outer name the comprehension's pattern names
    /// joins, so a non-entity one is the binder's type conflict. Its
    /// path variable is an assignment, not a join, so it shadows an
    /// outer name of the same spelling whatever that name's kind — the
    /// name is therefore not an import at all (the plan-time twin of the
    /// runtime seed's own filter), and the body's MATCH binds it freely.
    /// `path_shadow` is that variable: once the body scope is built it is
    /// dropped from every name table the scope carries
    /// ([`Self::drop_name`]).
    fn comprehension_body(env: Env, value: ValueFacts, path_shadow: Option<&SmallName>) -> Self {
        let imports = env.keys().cloned().collect();
        let mut scope = Self::stage(env, imports, value);
        if let Some(name) = path_shadow {
            scope.drop_name(name);
        }
        scope
    }

    /// An `EXISTS`/`COUNT`/`COLLECT` body, by the spelling it was lowered from: a
    /// user-written subquery is an [`Self::expression_body`], a pattern
    /// comprehension's synthesized body a [`Self::comprehension_body`].
    pub(crate) fn origin_body(env: Env, value: ValueFacts, origin: &SubqueryOrigin) -> Self {
        match origin {
            SubqueryOrigin::Subquery => Self::expression_body(env, value),
            SubqueryOrigin::Comprehension { path_shadow } => {
                Self::comprehension_body(env, value, path_shadow.as_ref())
            }
        }
    }

    /// A FOREACH body: it shares the enclosing scope (`outer`), so nothing is
    /// an aggregation import; the enclosing names are shadowable by the
    /// body's own CREATE/MERGE declarations — a VALUE constant excepted,
    /// by [`without_value_consts`]' one rule — while the loop variable —
    /// declared in the body's own scope, even when an enclosing scope bound
    /// the same name — is not. The enclosing VALUE facts carry over, the
    /// loop variable's own spelling dropped from them.
    pub(crate) fn foreach_body(outer: &Scope, loop_variable: &SmallName) -> Self {
        let mut scope = outer.clone();
        scope.imports = crate::agg::Imports::new();
        scope.shadowable =
            without_value_consts(outer.env.keys().cloned().collect(), &outer.value.consts);
        scope.drop_name(loop_variable);
        scope.env.insert_name(loop_variable.clone(), Binding::Value);
        scope
    }

    /// Drop one name from every table the scope carries — the env, the
    /// VALUE constants, the star exclusion, the aggregation imports and
    /// the shadowable set alike — the one removal step a synthesized
    /// binding (a comprehension's path variable, a FOREACH loop
    /// variable) needs so no table still names it.
    pub(crate) fn drop_name(&mut self, name: &SmallName) {
        name.with_str(|text| {
            self.imports.remove(text);
            self.shadowable.remove(text);
            self.value.consts.remove(text);
            self.value.star_excluded.remove(text);
        });
        self.env.remove_name(name);
    }

    /// The projection-boundary transition every clause that projects a
    /// new scope shares — a `WITH`, a conditional's arms, a `NEXT` stage's
    /// successor: assigns the boundary's new `env` and advances the VALUE
    /// facts in the same step — the VALUE constants stay in `env`
    /// (visible to every later clause), their kinds read from the
    /// incoming `env` (the one carrier) and re-seated in the boundary's,
    /// and the star exclusion is re-derived as the constants `exported`
    /// did not list by name — a later `RETURN *` expands to them again
    /// only when the boundary exported them. The one transition the
    /// three boundaries ride ([`chain::StageSeed::successor`]'s chain
    /// form): no caller sequences the env assignment and the VALUE
    /// advance by hand.
    pub(crate) fn advance_projection(&mut self, env: Env, exported: &[String]) {
        let mut env = env;
        for name in &self.value.consts {
            let binding = self
                .env
                .get(name)
                .copied()
                .expect("a VALUE constant is always bound in the scope's env");
            env.insert(name.clone(), binding);
        }
        self.env = env;
        self.value.star_excluded = self
            .value
            .consts
            .iter()
            .filter(|name| !exported.contains(*name))
            .cloned()
            .collect();
    }

    /// The `WITH` boundary's projection advance, end to end: derives the
    /// boundary's exported set — the projected names, plus under `*` the
    /// VALUE constants the star re-exports (the current exclusion's
    /// complement, so a later `RETURN *` expands them again) — and the
    /// continuation env (under `*` the incoming scope extended with the
    /// projections, else the projections alone), then rides
    /// [`Self::advance_projection`]'s one transition. The star exclusion
    /// is derived once, in one direction, inside the scope: no caller
    /// spells the exported set a projection boundary implies.
    pub(crate) fn advance_with_projection(&mut self, projected: Env, has_star: bool) {
        let mut exported: Vec<String> = projected.keys().cloned().collect();
        if has_star {
            exported.extend(
                self.value
                    .consts
                    .iter()
                    .filter(|name| !self.value.star_excluded.contains(*name))
                    .cloned(),
            );
        }
        let env = if has_star {
            let mut env = self.env.clone();
            env.extend(projected);
            env
        } else {
            projected
        };
        self.advance_projection(env, &exported);
    }

    /// The VALUE-constant shadow refusal one binding clause obeys: a
    /// name the scope's VALUE constants hold is never (re)bound here —
    /// the definition's spelling owns the name for the whole scope. The
    /// UNWIND alias and the LOAD CSV variable read it — one rule, one
    /// spelling. No shadowable exception exists: a constant's name can
    /// never sit in the scope's shadowable set —
    /// [`without_value_consts`] removes the constants at body-scope
    /// construction, the front end refuses a VALUE declaration of any
    /// name an enclosing scope already declared, and
    /// [`name_is_admissible`] refuses a name the scope's `env` already
    /// carries — so a shadowable constant is not representable, and the
    /// rule needs no second conjunct.
    pub(crate) fn refuse_value_const_shadow(&self, name: &SmallName) -> Result<()> {
        if name.with_str(|text| self.value.consts.contains(text)) {
            return Err(name.with_str(Error::duplicate_variable));
        }
        Ok(())
    }

    pub(crate) fn expr_ctx(&self) -> ExprCtx<'_> {
        ExprCtx::new(&self.env, &self.value)
    }
}

/// The admission question every binding list asks — may `name` bind
/// here: no scope binding already carries it, and no earlier binding of
/// the same list took it (`seen`). One modelled spelling for the VALUE
/// binding list and a CALL's YIELD names, the two sites whose refusal
/// is the duplicate-variable error, instead of the fused `||` whose
/// second operand mutates `seen` inside a truthiness test.
fn name_is_admissible(env: &Env, seen: &mut HashSet<String>, name: &SmallName) -> bool {
    !env.contains_name(name) && name.with_str(|text| seen.insert(text.to_string()))
}

/// The per-level VALUE-definition binder/validator, shared by
/// `Query.value_defs` (the stage level) and `SingleQuery.value_defs`
/// (the part level): every binding checked, classified and entered into
/// the scope as a VALUE constant. Returns whether the list carried
/// definitions — the level fact the VALUE-boundary composition rules
/// read (the direct `IN TRANSACTIONS` refusal), so "this level carries
/// VALUE definitions" is derived once, here, never re-guarded at the
/// call sites. An empty list is a no-op that answers `false`.
///
/// The constants enter `env`/`value.consts`/`value.star_excluded` only —
/// never the scope's `imports` (the chain's declared set is fixed at
/// its seed; the aggregation checks admit the constants as per-row
/// constants through [`crate::agg::relaxed_imports`], their own
/// boundary). A binding's expression sees the scope's imports plus the
/// constants already bound: a later definition reads an earlier one,
/// and a body's definitions read the body's imports.
pub(crate) fn validate_value_defs(
    value_defs: &[ValueClause],
    scope: &mut Scope,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
) -> Result<bool> {
    let saw_defs = !value_defs.is_empty();
    if saw_defs {
        scope.value.enclosing = true;
    }
    for clause in value_defs {
        // The visible name set is the aggregation boundary's own union —
        // the declared imports plus the VALUE constants — derived through
        // [`crate::agg::relaxed_imports`], the one spelling of that rule.
        let visible = crate::agg::relaxed_imports(&scope.imports, &scope.value.consts);
        let const_env: Env = scope
            .env
            .iter()
            .filter(|(k, _)| visible.contains(k.as_str()))
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        let mut clause_bindings: Vec<(SmallName, Binding)> =
            Vec::with_capacity(clause.bindings.len());
        let mut seen: HashSet<String> = HashSet::with_capacity(clause.bindings.len());
        for binding in &clause.bindings {
            if !name_is_admissible(&scope.env, &mut seen, &binding.name) {
                return Err(binding.name.with_str(Error::duplicate_variable));
            }
            crate::agg::refuse_aggregation(&binding.expr, "VALUE")?;
            check_expr(
                scope.expr_ctx().with_env(&const_env),
                is_write_procedure,
                &binding.expr,
            )?;
            let kind = match &binding.expr {
                Expr::Variable(v) => resolve_bound(&const_env, v)?,
                other => Binding::of_static_expr(other).unwrap_or(Binding::Value),
            };
            clause_bindings.push((binding.name.clone(), kind));
        }
        for (name, kind) in clause_bindings {
            let key = name.to_string();
            scope.env.insert(key.clone(), kind);
            scope.value.consts.insert(key.clone());
            scope.value.star_excluded.insert(key);
        }
    }
    Ok(saw_defs)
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
) -> Result<WriteHistory> {
    refuse_empty_part(clauses)?;
    let substantive = crate::clause_kind::query_clause_count(clauses);
    refuse_composed_ddl(clauses, substantive, &scope.value)?;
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
            Clause::Catalog(command) => check_catalog_clause(&mut scope.env, command)?,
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
                args,
                yield_items,
                where_clause,
                ..
            } => check_call_clause(
                &mut scope,
                is_write_procedure,
                position,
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
            Clause::Return { .. } => check_return_clause(&scope, is_write_procedure, c)?,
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
                ..
            } => check_call_subquery_clause(
                &mut scope,
                is_write_procedure,
                position,
                query,
                call_scope,
                in_transactions.as_ref(),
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
    Ok(write_history)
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
