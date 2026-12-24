//! Validation scope and its explicit transitions: [`ValueFacts`] (the
//! active `VALUE` preamble constants and `*`-exclusion state) and
//! [`Scope`] (the binding environment, imports, shadowable set, `VALUE`
//! facts, and optional safe-mode provenance advancing together).

use std::collections::{HashMap, HashSet};

use relate_core::{Error, Result};
use relate_ir::{Expr, PathPattern, SearchClause, SubqueryOrigin, ValueClause};
use relate_names::SmallName;

use crate::binding::{bind_path, resolve_bound, Binding, Env, EnvBridge};
use crate::expr_check::{check_expr, ExprCtx};
use crate::pattern::check_juxtaposition;

use super::name_is_admissible;
use super::safe_mode::{self, join_prov_envs, ProvEntry, ProvEnv};

/// A binding environment paired with its optional safe-mode provenance table:
/// one carrier for transitions that derive a subset of an existing scope or
/// replace a scope's bindings while preserving safe-mode tracking.
pub(crate) struct TrackedEnv {
    pub(crate) env: Env,
    pub(crate) prov: Option<ProvEnv>,
}

impl TrackedEnv {
    pub(crate) fn new(env: Env, prov: Option<ProvEnv>) -> Self {
        Self { env, prov }
    }

    fn empty_matching(prov: &Option<ProvEnv>) -> Self {
        Self {
            env: Env::new(),
            prov: prov.as_ref().map(|_| ProvEnv::new()),
        }
    }
}

/// A validated stage's exported columns, paired with each column's
/// safe-mode provenance when safe mode is active — one value across the
/// stage/subquery seam so export names and their provenance travel
/// together and can never miss a column.
pub(crate) enum StageOutputs {
    Untracked(Vec<String>),
    Tracked(Vec<(String, ProvEntry)>),
}

impl StageOutputs {
    pub(crate) fn from_stage(names: Vec<String>, prov: Option<ProvEnv>) -> Result<Self> {
        match prov {
            None => Ok(Self::Untracked(names)),
            Some(prov) => names
                .into_iter()
                .map(|name| {
                    let entry = prov.get(&name).cloned().ok_or_else(|| {
                        Error::internal(format!(
                            "validated stage output `{name}` missing safe-mode provenance"
                        ))
                    })?;
                    Ok((name, entry))
                })
                .collect::<Result<Vec<_>>>()
                .map(Self::Tracked),
        }
    }

    pub(crate) fn names(&self) -> Vec<String> {
        match self {
            Self::Untracked(names) => names.clone(),
            Self::Tracked(entries) => entries.iter().map(|(name, _)| name.clone()).collect(),
        }
    }

    pub(crate) fn into_names(self) -> Vec<String> {
        match self {
            Self::Untracked(names) => names,
            Self::Tracked(entries) => entries.into_iter().map(|(name, _)| name).collect(),
        }
    }

    /// Merge every exported column (as `Binding::Value`, plus its
    /// safe-mode provenance when tracked) into `(env, prov)`, returning
    /// the exported names in declaration order. One tracking-state gate
    /// across every stage, subquery, and conditional consumer.
    pub(crate) fn merge_into(
        self,
        env: &mut Env,
        prov: &mut Option<ProvEnv>,
    ) -> Result<Vec<String>> {
        match (self, prov) {
            (Self::Untracked(names), None) => {
                for name in &names {
                    env.insert(name.clone(), Binding::Value);
                }
                Ok(names)
            }
            (Self::Tracked(entries), Some(prov_env)) => {
                let mut names = Vec::with_capacity(entries.len());
                for (name, entry) in entries {
                    prov_env.insert(name.clone(), entry);
                    env.insert(name.clone(), Binding::Value);
                    names.push(name);
                }
                Ok(names)
            }
            _ => Err(Error::internal(
                "stage output tracking did not match enclosing scope",
            )),
        }
    }

    /// Verify that another conditional arm exports the same column multiset
    /// and join its safe-mode provenance per column into this carrier.
    pub(crate) fn join_alternation_arm(self, other: Self) -> Result<Self> {
        let left_names = self.names();
        let right_names = other.names();
        if !relate_model::name_list::same_name_multiset(&left_names, &right_names) {
            return Err(Error::syntax(
                "ColumnNameConflict: conditional branches must return the same columns",
            ));
        }
        match (self, other) {
            (Self::Untracked(names), Self::Untracked(_)) => Ok(Self::Untracked(names)),
            (Self::Tracked(left), Self::Tracked(right)) => {
                let mut joined: ProvEnv = left.into_iter().collect();
                join_prov_envs(&mut joined, right.into_iter().collect());
                Self::from_stage(left_names, Some(joined))
            }
            _ => Err(Error::internal(
                "conditional arm tracking did not match across branches",
            )),
        }
    }
}

/// Whether a `VALUE` constant is currently visible to `*` expansion.
/// Every constant starts `Excluded` (plain `RETURN *` omits it) and flips to
/// `Included` once an explicit projection or `NEXT` stage exports it by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StarExport {
    Excluded,
    Included,
}

/// The VALUE facts one validation scope carries, as one explicit state:
/// either unenclosed by any VALUE preamble, or enclosed with one table mapping
/// each active VALUE constant name to its `*`-visibility bit, so the subset
/// invariant holds by construction.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum ValueFacts {
    #[default]
    Unenclosed,
    Enclosed(HashMap<String, StarExport>),
}

impl ValueFacts {
    fn enclosed_empty() -> Self {
        Self::Enclosed(HashMap::new())
    }

    /// Derive a nested body's initial `ValueFacts`: preserves whether an
    /// enclosing `VALUE` preamble exists, starting with no inherited constants.
    pub(crate) fn inherit_enclosure(&self) -> Self {
        match self {
            Self::Unenclosed => Self::Unenclosed,
            Self::Enclosed(_) => Self::enclosed_empty(),
        }
    }

    pub(crate) fn encloses_clause_list(&self) -> bool {
        matches!(self, Self::Enclosed(_))
    }

    pub(crate) fn const_names(&self) -> impl Iterator<Item = &String> {
        match self {
            Self::Unenclosed => None,
            Self::Enclosed(consts) => Some(consts.keys()),
        }
        .into_iter()
        .flatten()
    }

    pub(crate) fn has_const(&self, name: &str) -> bool {
        matches!(self, Self::Enclosed(consts) if consts.contains_key(name))
    }

    pub(crate) fn star_excludes(&self, name: &str) -> bool {
        matches!(
            self,
            Self::Enclosed(consts) if consts.get(name) == Some(&StarExport::Excluded)
        )
    }

    /// The one `Unenclosed -> Enclosed` transition, called once when entering
    /// a non-empty `VALUE` definition list.
    pub(crate) fn enclose(&mut self) {
        if matches!(self, Self::Unenclosed) {
            *self = Self::enclosed_empty();
        }
    }

    /// Record a `VALUE` constant in an already-enclosed scope.
    pub(crate) fn insert_const(&mut self, name: String) -> Result<()> {
        let Self::Enclosed(consts) = self else {
            return Err(Error::internal(
                "insert_const called on an unenclosed ValueFacts",
            ));
        };
        consts.insert(name, StarExport::Excluded);
        Ok(())
    }

    pub(crate) fn remove(&mut self, name: &str) {
        if let Self::Enclosed(consts) = self {
            consts.remove(name);
        }
    }

    pub(crate) fn exclude_unexported(&mut self, exported: &[String]) {
        if let Self::Enclosed(consts) = self {
            for (name, visibility) in consts.iter_mut() {
                *visibility = if exported.contains(name) {
                    StarExport::Included
                } else {
                    StarExport::Excluded
                };
            }
        }
    }

    pub(crate) fn include_exported(&mut self, exported: &[String]) {
        if let Self::Enclosed(consts) = self {
            for name in exported {
                if let Some(visibility) = consts.get_mut(name) {
                    *visibility = StarExport::Included;
                }
            }
        }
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
fn without_value_consts(mut shadowable: HashSet<String>, value: &ValueFacts) -> HashSet<String> {
    shadowable.retain(|name| !value.has_const(name));
    shadowable
}

/// The scope one validation pass runs over. The parts travel together
/// because every boundary derives them from *one* fact — what the body
/// may see — and passing them as parallel arguments let a call site pair
/// the wrong import or shadowable set with an environment. Each boundary
/// has a named constructor.
///
/// Walk state is not scope state: the 42I25 write history a validation
/// walk accumulates is the walk's own ([`super::write::WriteHistory`],
/// threaded by the clause and stage loops), never a field here.
#[derive(Clone)]
pub(crate) struct Scope {
    pub(crate) env: Env,
    pub(crate) imports: crate::agg::Imports,
    pub(crate) shadowable: HashSet<String>,
    pub(crate) value: ValueFacts,
    /// Present iff safe mode is enabled (ADR-1009): tracks per-binding entity
    /// provenance through the exact same scope transitions as `env`.
    pub(crate) safe_mode: Option<safe_mode::ProvEnv>,
    /// Whether an enclosing expression subquery has already passed the
    /// full-tree write sweep ([`super::write::SubqueryWriteGate`]).
    pub(crate) subquery_write_gate: super::write::SubqueryWriteGate,
}

impl Scope {
    /// A plain stage: `imports` is the caller's own carried import set —
    /// a statement chain's is empty at every stage, a `CALL { … }` body's
    /// is its declared (or whole-row) imports, fixed at the body's seed
    /// and threaded unchanged through its own `NEXT` stages. Nothing is
    /// shadowable (a same-scope rebinding is a type conflict). The VALUE
    /// facts ride with it as one value.
    pub(crate) fn stage(
        env: Env,
        imports: crate::agg::Imports,
        value: ValueFacts,
        safe_mode: Option<safe_mode::ProvEnv>,
        subquery_write_gate: super::write::SubqueryWriteGate,
    ) -> Self {
        Self {
            env,
            imports,
            shadowable: HashSet::new(),
            value,
            safe_mode,
            subquery_write_gate,
        }
    }

    /// An expression-subquery body (`EXISTS`/`COUNT`/`COLLECT`): every outer
    /// name is an import, and the non-entity ones are shadowable — a VALUE
    /// binding excepted, by [`without_value_consts`]' one rule.
    pub(crate) fn expression_body(
        env: Env,
        value: ValueFacts,
        subquery_write_gate: super::write::SubqueryWriteGate,
    ) -> Self {
        let imports = env.keys().cloned().collect();
        let shadowable = without_value_consts(crate::binding::shadowable_imports(&env), &value);
        Self {
            env,
            imports,
            shadowable,
            value,
            safe_mode: None,
            subquery_write_gate,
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
    fn comprehension_body(
        env: Env,
        value: ValueFacts,
        path_shadow: Option<&SmallName>,
        subquery_write_gate: super::write::SubqueryWriteGate,
    ) -> Self {
        let imports = env.keys().cloned().collect();
        let mut scope = Self::stage(env, imports, value, None, subquery_write_gate);
        if let Some(name) = path_shadow {
            scope.drop_name(name);
        }
        scope
    }

    /// An `EXISTS`/`COUNT`/`COLLECT` body, by the spelling it was lowered from: a
    /// user-written subquery is an [`Self::expression_body`], a pattern
    /// comprehension's synthesized body a [`Self::comprehension_body`].
    pub(crate) fn origin_body(
        env: Env,
        value: ValueFacts,
        origin: &SubqueryOrigin,
        subquery_write_gate: super::write::SubqueryWriteGate,
    ) -> Self {
        match origin {
            SubqueryOrigin::Subquery => Self::expression_body(env, value, subquery_write_gate),
            SubqueryOrigin::Comprehension { path_shadow } => {
                Self::comprehension_body(env, value, path_shadow.as_ref(), subquery_write_gate)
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
    pub(crate) fn foreach_body(outer: &Scope, loop_variable: &SmallName, list: &Expr) -> Self {
        let mut scope = outer.clone();
        scope.imports = crate::agg::Imports::new();
        scope.shadowable = without_value_consts(outer.env.keys().cloned().collect(), &outer.value);
        scope.drop_for_rebind(loop_variable);
        scope.bind(loop_variable.to_string(), Binding::Value, |prov| {
            safe_mode::expr_provenance(list, prov)
        });
        scope
    }

    /// Clear a name's auxiliary scope tables (`imports`, `shadowable`,
    /// `value`) ahead of an in-place [`Self::bind`], leaving `env` and
    /// `safe_mode` intact so the rebind expression still reads the
    /// enclosing provenance before overwriting it.
    fn drop_for_rebind(&mut self, name: &SmallName) {
        name.with_str(|text| {
            self.imports.remove(text);
            self.shadowable.remove(text);
            self.value.remove(text);
        });
    }

    /// Drop one name from every table the scope carries — the env, the
    /// VALUE constants, the star exclusion, the aggregation imports, the
    /// shadowable set and the safe-mode provenance table alike — the one
    /// removal step a comprehension's shadowed path variable needs so no
    /// table still names it.
    pub(crate) fn drop_name(&mut self, name: &SmallName) {
        self.drop_for_rebind(name);
        name.with_str(|text| {
            if let Some(prov) = &mut self.safe_mode {
                prov.remove(text);
            }
        });
        self.env.remove_name(name);
    }

    /// Bind one name into the env and, when safe mode is active, into
    /// the safe-mode provenance table together — the insert twin of
    /// [`Self::drop_name`]. `entry` runs only when `self.safe_mode` is
    /// `Some`, so untracked scopes skip provenance work and tracked
    /// scopes always insert an explicit entry with no silent default.
    pub(crate) fn bind(
        &mut self,
        name: String,
        binding: Binding,
        entry: impl FnOnce(&safe_mode::ProvEnv) -> safe_mode::ProvEntry,
    ) {
        if let Some(prov_env) = &mut self.safe_mode {
            let e = entry(prov_env);
            prov_env.insert(name.clone(), e);
        }
        self.env.insert(name, binding);
    }

    /// Bind a clause's fresh variable into the scope, enforcing the
    /// VALUE-constant shadow refusal before inserting into both `env` and
    /// `safe_mode`: a name the scope's VALUE constants hold is never
    /// (re)bound by a clause (`UNWIND`, `LOAD CSV`, catalog `SHOW`
    /// outputs) — the definition's spelling owns the name for the whole
    /// scope.
    pub(crate) fn bind_new(
        &mut self,
        name: String,
        binding: Binding,
        entry: impl FnOnce(&safe_mode::ProvEnv) -> safe_mode::ProvEntry,
    ) -> Result<()> {
        if self.value.has_const(&name) {
            return Err(Error::duplicate_variable(&name));
        }
        self.bind(name, binding, entry);
        Ok(())
    }

    /// Validate a stage's or part's `VALUE` definitions and seat them into
    /// `env`, safe-mode provenance, and `value` in one transition.
    ///
    /// Entering a non-empty definition list marks this scope enclosed through
    /// [`ValueFacts::enclose`]. Constants never enter `imports` (the chain's
    /// declared set is fixed at its seed; aggregation checks admit constants
    /// through [`crate::agg::relaxed_imports`]). A binding's expression sees
    /// the scope's imports plus the constants already bound.
    pub(crate) fn advance_value_defs(
        &mut self,
        value_defs: &[ValueClause],
        is_write_procedure: &mut impl FnMut(&str) -> bool,
    ) -> Result<()> {
        if !value_defs.is_empty() {
            self.value.enclose();
        }
        for clause in value_defs {
            let visible = crate::agg::relaxed_imports(&self.imports, &self.value);
            let const_env: Env = self
                .env
                .iter()
                .filter(|(k, _)| visible.contains(k.as_str()))
                .map(|(k, v)| (k.clone(), *v))
                .collect();
            let mut clause_bindings: Vec<(SmallName, Binding, &Expr)> =
                Vec::with_capacity(clause.bindings.len());
            let mut seen: HashSet<String> = HashSet::with_capacity(clause.bindings.len());
            for binding in &clause.bindings {
                if !name_is_admissible(&self.env, &mut seen, &binding.name) {
                    return Err(binding.name.with_str(Error::duplicate_variable));
                }
                crate::agg::refuse_aggregation(&binding.expr, "VALUE")?;
                check_expr(
                    self.expr_ctx().with_env(&const_env),
                    is_write_procedure,
                    &binding.expr,
                )?;
                let kind = match &binding.expr {
                    Expr::Variable(v) => resolve_bound(&const_env, v)?,
                    other => Binding::of_static_expr(other).unwrap_or(Binding::Value),
                };
                clause_bindings.push((binding.name.clone(), kind, &binding.expr));
            }
            for (name, kind, expr) in clause_bindings {
                let key = name.to_string();
                self.bind(key.clone(), kind, |prov| {
                    safe_mode::expr_provenance(expr, prov)
                });
                self.value.insert_const(key)?;
            }
        }
        Ok(())
    }

    /// Empty tracked environment matching this scope's safe-mode tracking state.
    pub(crate) fn empty_tracked(&self) -> TrackedEnv {
        TrackedEnv::empty_matching(&self.safe_mode)
    }

    /// Clone this scope's binding environment and safe-mode provenance together.
    pub(crate) fn tracked_clone(&self) -> TrackedEnv {
        TrackedEnv::new(self.env.clone(), self.safe_mode.clone())
    }

    /// Copy `names`' bindings and (when tracked) safe-mode provenance entries
    /// from this scope into `dst`, returning a typed internal error if tracking
    /// state mismatches or any requested binding or provenance entry is absent.
    fn copy_bindings_into<'a>(
        &self,
        names: impl IntoIterator<Item = &'a str>,
        role: &str,
        dst: &mut TrackedEnv,
    ) -> Result<()> {
        if self.safe_mode.is_some() != dst.prov.is_some() {
            return Err(Error::internal(
                "scope tracking state did not match target environment",
            ));
        }
        for name in names {
            let binding = self.env.get(name).copied().ok_or_else(|| {
                Error::internal(format!("{role} `{name}` missing from scope env"))
            })?;
            dst.env.insert(name.to_string(), binding);
            if let (Some(prev), Some(next)) = (&self.safe_mode, &mut dst.prov) {
                let entry = prev.get(name).ok_or_else(|| {
                    Error::internal(format!("{role} `{name}` missing safe-mode provenance"))
                })?;
                next.insert(name.to_string(), entry.clone());
            }
        }
        Ok(())
    }

    /// Derive a tracked subset of this scope's bindings and safe-mode
    /// provenance for `names`.
    pub(crate) fn subset<'a>(
        &self,
        names: impl IntoIterator<Item = &'a str>,
        role: &str,
    ) -> Result<TrackedEnv> {
        let mut dst = self.empty_tracked();
        self.copy_bindings_into(names, role, &mut dst)?;
        Ok(dst)
    }

    /// Bind a `MATCH` / `OPTIONAL MATCH` clause's path patterns into `env`
    /// and advance `safe_mode` provenance in one transition so `env` and
    /// provenance never diverge across a `MATCH` clause.
    pub(crate) fn bind_match_patterns(
        &mut self,
        optional: bool,
        patterns: &[PathPattern],
        where_clause: Option<&Expr>,
        search: Option<&SearchClause>,
    ) -> Result<()> {
        for p in patterns {
            check_juxtaposition(p)?;
            bind_path(&mut self.env, p, &self.shadowable)?;
        }
        if let Some(prov) = &mut self.safe_mode {
            safe_mode::record_match_provenance(prov, optional, patterns, where_clause, search);
        }
        Ok(())
    }

    /// Seat a `CALL { … }` subquery's exported columns and optional
    /// `REPORT STATUS` map variable into this enclosing scope.
    pub(crate) fn advance_call_outputs(
        &mut self,
        outputs: StageOutputs,
        status_name: Option<&SmallName>,
    ) -> Result<()> {
        outputs.merge_into(&mut self.env, &mut self.safe_mode)?;
        if let Some(status) = status_name {
            self.bind(status.to_string(), Binding::Map, |_| {
                safe_mode::ProvEntry::narrowed()
            });
        }
        Ok(())
    }

    /// Seat `outputs` onto a prepared [`TrackedEnv`] seed and advance `VALUE`
    /// star-exclusion, returning the exported column names.
    fn seat(&mut self, mut next: TrackedEnv, outputs: StageOutputs) -> Result<Vec<String>> {
        let exported = outputs.merge_into(&mut next.env, &mut next.prov)?;
        self.advance_projection(next, &exported)?;
        Ok(exported)
    }

    /// Advance this scope across a `NEXT` stage boundary: keep the
    /// inherited bindings, seat the previous stage's exported columns and
    /// provenance, and re-derive `VALUE` star-exclusion. Returns the
    /// exported column names.
    pub(crate) fn advance_next_stage(&mut self, outputs: StageOutputs) -> Result<Vec<String>> {
        self.seat(self.tracked_clone(), outputs)
    }

    /// Replace the enclosing scope with a braced block's exported columns,
    /// carrying each column's safe-mode provenance alongside its binding.
    pub(crate) fn advance_braced_call(&mut self, outputs: StageOutputs) -> Result<()> {
        self.seat(self.empty_tracked(), outputs)?;
        Ok(())
    }

    /// Seat a conditional clause's agreed arm columns into this scope,
    /// carrying each column's joined safe-mode provenance alongside its
    /// binding and keeping any still-in-scope imports before re-seating
    /// `VALUE` constants.
    pub(crate) fn advance_alternation(&mut self, outputs: StageOutputs) -> Result<()> {
        let live_imports: Vec<&str> = self
            .imports
            .iter()
            .filter(|import| self.env.contains_key(import.as_str()))
            .map(String::as_str)
            .collect();
        let tracked = self.subset(live_imports, "scope import")?;
        self.seat(tracked, outputs)?;
        Ok(())
    }

    fn advance_projection(&mut self, next: TrackedEnv, exported: &[String]) -> Result<()> {
        self.re_seat_env(next)?;
        self.value.exclude_unexported(exported);
        Ok(())
    }

    fn re_seat_env(&mut self, mut next: TrackedEnv) -> Result<()> {
        let const_names: Vec<&str> = self.value.const_names().map(String::as_str).collect();
        self.copy_bindings_into(const_names, "VALUE constant", &mut next)?;
        self.env = next.env;
        self.safe_mode = next.prov;
        Ok(())
    }

    /// The `WITH` boundary's replacing projection advance (no `*`).
    pub(crate) fn advance_with_projection(
        &mut self,
        projected: Env,
        projected_prov: Option<safe_mode::ProvEnv>,
    ) -> Result<()> {
        let exported: Vec<String> = projected.keys().cloned().collect();
        self.advance_projection(TrackedEnv::new(projected, projected_prov), &exported)
    }

    /// The `WITH *` boundary's extending projection advance: keeps the
    /// incoming bindings alongside the explicit items and un-excludes any
    /// re-exported `VALUE` constants.
    pub(crate) fn advance_with_star_projection(
        &mut self,
        projected: Env,
        projected_prov: Option<safe_mode::ProvEnv>,
    ) -> Result<()> {
        let exported: Vec<String> = projected.keys().cloned().collect();
        let mut env = self.env.clone();
        env.extend(projected);
        self.re_seat_env(TrackedEnv::new(env, projected_prov))?;
        self.value.include_exported(&exported);
        Ok(())
    }

    pub(crate) fn expr_ctx(&self) -> ExprCtx<'_> {
        ExprCtx::new(&self.env, &self.value).with_subquery_write_gate(self.subquery_write_gate)
    }
}

#[cfg(test)]
mod value_facts_tests {
    use super::*;

    #[test]
    fn unenclosed_is_default_empty_and_transitions_cleanly_to_enclosed() {
        let mut facts = ValueFacts::default();
        assert_eq!(facts, ValueFacts::Unenclosed);
        assert!(!facts.encloses_clause_list());
        assert_eq!(facts.const_names().count(), 0);
        assert!(facts.insert_const("c".to_string()).is_err());

        facts.remove("x");
        facts.exclude_unexported(&["x".to_string()]);
        assert_eq!(facts, ValueFacts::Unenclosed);

        facts.enclose();
        facts.insert_const("c".to_string()).unwrap();
        assert!(facts.encloses_clause_list());
        assert!(facts.has_const("c"));
        assert!(facts.star_excludes("c"));

        facts.exclude_unexported(&["c".to_string()]);
        assert!(facts.has_const("c"));
        assert!(!facts.star_excludes("c"));

        facts.remove("c");
        assert!(facts.encloses_clause_list());
        assert!(!facts.has_const("c"));
        assert!(!facts.star_excludes("c"));
    }
}

#[cfg(test)]
mod scope_projection_tests {
    use super::*;

    #[test]
    fn scope_projection_advance_re_exports_unexcluded_consts_under_star() {
        let mut env = Env::new();
        env.insert("c".to_string(), Binding::Value);
        env.insert("d".to_string(), Binding::Value);
        env.insert("e".to_string(), Binding::Value);
        let mut value = ValueFacts::Unenclosed;
        value.enclose();
        value.insert_const("c".to_string()).unwrap();
        value.insert_const("d".to_string()).unwrap();
        value.insert_const("e".to_string()).unwrap();
        let mut scope = Scope::stage(
            env,
            crate::agg::Imports::new(),
            value,
            None,
            crate::validate::write::SubqueryWriteGate::Pending,
        );

        let mut projected = Env::new();
        projected.insert("c".to_string(), Binding::Value);
        scope.advance_with_projection(projected, None).unwrap();
        assert!(!scope.value.star_excludes("c"));
        assert!(scope.value.star_excludes("d"));
        assert!(scope.value.star_excludes("e"));

        let mut star_projected = Env::new();
        star_projected.insert("d".to_string(), Binding::Value);
        scope
            .advance_with_star_projection(star_projected, None)
            .unwrap();
        assert!(!scope.value.star_excludes("c"));
        assert!(!scope.value.star_excludes("d"));
        assert!(scope.value.star_excludes("e"));
        assert!(scope.env.contains_key("c"));
        assert!(scope.env.contains_key("d"));
        assert!(scope.env.contains_key("e"));
    }
}
