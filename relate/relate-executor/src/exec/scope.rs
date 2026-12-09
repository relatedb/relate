//! Row scope helpers: `RETURN *` column names, `CALL { … }` read rules,
//! post-write row refresh, and the executor's one VALUE-scope carrier
//! ([`ExecScope`], ADR-0811) with the star-exclusion relations and the
//! seeding ladder every stage, part and nested-body entry rides.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use relate_core::{Error, Result, Value};
use relate_ir::{
    walk_pattern_elements, CallScope, Clause, Expr, OrderItem, PathPattern, PatternElement,
    Projection, SingleQuery, ValueClause,
};
use relate_names::SmallName;

use crate::eval::is_agg_expr;
use crate::eval::ValueScope;
use crate::overlay::is_internal_column;
use crate::overlay::{ActiveValueFrame, ExecGraph, ValueScopeGuard};
use crate::row::Row;

/// The output names of a projection's non-`*` items, in item order —
/// the one walk the parked-prefix check, the sink's output names and the
/// result-column models read.
pub(crate) fn projection_names(items: &[Projection]) -> Vec<String> {
    items
        .iter()
        .enumerate()
        .filter(|(_, p)| !is_star_item(p))
        .map(|(i, p)| p.output_name(i))
        .collect()
}

/// A result column of a rectangular projection row: every projection path
/// binds each result column name — and, at projection time, every parked
/// `__ord*` sort key ([`park_order_keys`]) — on every row by contract, so a
/// missing name is a bug, not a null. The sites that assert it: the result
/// materialization ([`return_result`]), the named-column reads
/// ([`fill_columns`] — the parked-key readback and the DISTINCT key
/// extraction both go through it), the sink's output construction, and the
/// declared-column move ([`super::take_declared_columns`]).
pub(crate) fn result_column<'r>(row: &'r Row, name: &str) -> &'r Value {
    row.get(name)
        .expect("projection rows carry every result column")
}

/// Whether the projection produces `name` as one of its output columns.
pub(crate) fn projects_name(items: &[Projection], name: &SmallName) -> bool {
    // The projected output names are the String rendering domain; the
    // IR variable probes them through the text bridge.
    name.with_str(|text| projects_name_text(items, text))
}

fn projects_name_text(items: &[Projection], name: &str) -> bool {
    items
        .iter()
        .enumerate()
        .any(|(index, item)| !is_star_item(item) && item.output_name(index) == name)
}

/// One projection's (`RETURN` / `WITH`) borrowed field bundle, so helpers
/// over a projection read named fields instead of positional parameters
/// (three of which are the identical `&Option<Expr>`). `where_clause` is
/// `None` for `RETURN`, the `WITH`'s own filter otherwise.
#[derive(Clone, Copy)]
pub(crate) struct ProjectionFields<'a> {
    pub distinct: bool,
    pub items: &'a [Projection],
    pub group_by: Option<&'a [Expr]>,
    pub order: &'a [OrderItem],
    pub skip: Option<&'a Expr>,
    pub limit: Option<&'a Expr>,
    pub where_clause: Option<&'a Expr>,
}

impl<'a> ProjectionFields<'a> {
    /// The one `RETURN`/`WITH` field extraction: the clause's projection
    /// fields in the shapes every consumer reads (group-by keys and the
    /// optional expressions as borrows), `None` for any other clause. All
    /// cap/sink/liveness sites consult this instead of re-destructuring the
    /// same seven fields.
    pub(crate) fn from_clause(clause: &'a Clause) -> Option<Self> {
        match clause {
            Clause::Return {
                distinct,
                group_by,
                items,
                order,
                skip,
                limit,
            } => Some(Self {
                distinct: *distinct,
                items,
                group_by: group_by.as_deref(),
                order,
                skip: skip.as_ref(),
                limit: limit.as_ref(),
                where_clause: None,
            }),
            Clause::With {
                distinct,
                group_by,
                items,
                order,
                skip,
                limit,
                where_clause,
                ..
            } => Some(Self {
                distinct: *distinct,
                items,
                group_by: group_by.as_deref(),
                order,
                skip: skip.as_ref(),
                limit: limit.as_ref(),
                where_clause: where_clause.as_ref(),
            }),
            _ => None,
        }
    }

    /// Whether an `ORDER BY` key or the `WITH` filter aggregates: the
    /// aggregating subclauses, which make a `DISTINCT` projection
    /// aggregating and route the filter to `HAVING`.
    pub(crate) fn subclause_aggregates(&self) -> bool {
        self.order.iter().any(|o| is_agg_expr(&o.expr))
            || self.where_clause.is_some_and(is_agg_expr)
    }

    /// Whether any projected item aggregates.
    pub(crate) fn items_aggregate(&self) -> bool {
        self.items.iter().any(|p| is_agg_expr(&p.expr))
    }

    /// [`Self::from_clause`] for the arm that has already matched a
    /// `WITH`/`RETURN`: the one place that states the invariant, as a
    /// typed engine error — never a panic beside the handled `None` of
    /// the same failure.
    pub(crate) fn of_projection(clause: &'a Clause) -> Result<Self> {
        Self::from_clause(clause).ok_or_else(|| {
            Error::internal("a projection arm was dispatched on a non-projection clause")
        })
    }
}

pub(crate) fn push_scope_name(names: &mut Vec<String>, name: impl Into<String>) {
    let name = name.into();
    if !names.iter().any(|n| n == &name) {
        names.push(name);
    }
}

/// The one walk of the names a path pattern BINDS: its path names (the outer
/// path variable and a named parenthesized subpath), every declared node and
/// relationship variable, then the element variables sunk in document order
/// through the canonical [`for_each_gpm_element_name`] walk (recursing into
/// quantified sub-paths). The names an element *reads* (its predicate,
/// property map, label expression) are not bindings — they reach the trim
/// through the IR's `clause_read_vars`, not this sink.
/// Every sink — null-binding, scope-set insertion, ordered column push —
/// differs only in what it does with the name.
pub(crate) fn for_each_pattern_bound_name(pattern: &PathPattern, sink: &mut impl FnMut(&str)) {
    // The names ride the IR's own representation; each sink call renders
    // through the allocation-free text read.
    for name in pattern.path_names() {
        name.with_str(|text| sink(text));
    }
    if let Some(name) = pattern.length_variable.as_deref() {
        name.with_str(|text| sink(text));
    }
    for node in &pattern.nodes {
        if let Some(variable) = &node.variable {
            variable.with_str(|text| sink(text));
        }
    }
    for rel in &pattern.rels {
        if let Some(variable) = &rel.variable {
            variable.with_str(|text| sink(text));
        }
    }
    // The element phase is the canonical walk, sunk in DOCUMENT order (the
    // pre-refactor contract): the caller's sink is order-sensitive —
    // `RETURN *` / `WITH *` column order and subquery export columns — so
    // the dedup is an order-preserving seen-set, never a HashSet iteration.
    let mut seen = HashSet::new();
    for_each_gpm_element_name(&pattern.elements, &mut |name| {
        if seen.insert(name.to_string()) {
            sink(name);
        }
    });
}

/// The one walk of the names a pattern element BINDS: each element's own
/// variable, recursing into quantified sub-paths, through the canonical
/// element walk.
fn for_each_gpm_element_name(elements: &[PatternElement], sink: &mut impl FnMut(&str)) {
    walk_pattern_elements(elements, &mut |payload| {
        if let Some(name) = payload.variable() {
            name.with_str(|text| sink(text));
        }
    });
}

/// The names one clause declares, in declaration order — the one walk of
/// the clause → bound-names vocabulary: pattern variables (a `MATCH`'s
/// attached `SEARCH` includes its `SCORE AS` column), `UNWIND` aliases,
/// the `LOAD CSV` variable, `CALL … YIELD` columns, and a projection's
/// non-`*` output names. Both consumers of the vocabulary fold over this
/// one walk — [`star_scope_names`] (the evolving scope: a `WITH` replaces
/// it) and [`declare_plan_names`] (the cumulative statement-wide declared
/// set) — so the two can never disagree about which names a clause binds.
/// This is the executor's walk over the *planned* clause; the front's
/// `clause_introduced_names` walks the parser AST before planning and also
/// folds the catalog commands' output columns, which no plan carries.
pub(crate) fn clause_declared_names(clause: &Clause) -> Vec<String> {
    let mut names = Vec::new();
    let pattern_names = |patterns: &[PathPattern], names: &mut Vec<String>| {
        for pattern in patterns {
            for_each_pattern_bound_name(pattern, &mut |name| {
                push_scope_name(names, name.to_string())
            });
        }
    };
    match clause {
        Clause::Match {
            patterns, search, ..
        } => {
            pattern_names(patterns, &mut names);
            // A `MATCH`'s attached `SEARCH` binds its `SCORE AS` column
            // exactly as a pattern variable does — `RETURN *` star-projects
            // it and the declaration walk records it.
            if let Some(score) = search.as_deref().and_then(|s| s.score_var.as_ref()) {
                push_scope_name(&mut names, score.to_string());
            }
        }
        Clause::Create { patterns } => pattern_names(patterns, &mut names),
        Clause::Merge { pattern, .. } => {
            for_each_pattern_bound_name(pattern, &mut |name| {
                push_scope_name(&mut names, name.to_string())
            });
        }
        Clause::Unwind { alias, .. } => push_scope_name(&mut names, alias.to_string()),
        Clause::LoadCsv { variable, .. } => push_scope_name(&mut names, variable.to_string()),
        Clause::Call { yield_items, .. } => {
            for name in yield_items.effective_names() {
                push_scope_name(&mut names, name.to_string());
            }
        }
        Clause::With { items, .. } | Clause::Return { items, .. } => {
            for name in projection_names(items) {
                push_scope_name(&mut names, name);
            }
        }
        _ => {}
    }
    names
}

/// The names a `RETURN *`/`WITH *` expands when there is no row to read them
/// off — the declared scope, so the empty table still has the right columns.
/// Every binding clause folds through the one per-clause vocabulary
/// ([`clause_declared_names`], which returns nothing for the non-binding
/// variants), so the star scope and the statement's declaration walk model
/// exactly the same names — a `LOAD CSV` alias or a later binding form
/// cannot appear in one and not the other. The only local policy is the
/// scope's own: a `WITH` replaces the carried names, the terminal `RETURN`
/// stops the walk.
pub(crate) fn star_scope_names(clauses: &[Clause]) -> Vec<String> {
    let mut names = Vec::new();
    for c in clauses {
        match c {
            Clause::With { items, .. } => {
                // A `WITH` replaces the scope; under `WITH *` it keeps the
                // names bound so far and adds the explicit items.
                let carried = std::mem::take(&mut names);
                names = return_columns(items, move || carried);
            }
            Clause::Return { .. } => break,
            _ => {
                for name in clause_declared_names(c) {
                    push_scope_name(&mut names, name);
                }
            }
        }
    }
    names.sort();
    names
}

/// Whether one projection item is the `*` item — the one spelling of the
/// per-item predicate every use site derives from.
pub(crate) fn is_star_item(item: &Projection) -> bool {
    matches!(item.expr, Expr::Star)
}

/// Whether a projection's item list carries a `*` item — the one spelling
/// of the list-level predicate, consulted by [`return_columns`] (which
/// expands it), the `WITH` arm of [`star_scope_names`] (which replaces the
/// carried scope) and the liveness walk ([`super::pushdown`], which gives
/// up on it).
pub(crate) fn has_star_item(items: &[Projection]) -> bool {
    items.iter().any(is_star_item)
}

/// The terminal `RETURN` of one UNION arm: its clause list (the declared
/// scope a `*` item expands) and its projection items. `None` when the arm
/// does not conclude in a `RETURN` (a `WHEN` body, `FINISH`, a write). The
/// one probe of that fact — [`return_columns`]'s callers
/// (`stage_export_columns`, `failed_batch_row`) read it instead of each
/// re-opening `clauses.last()`.
pub(crate) fn terminal_return_items(part: &SingleQuery) -> Option<(&[Clause], &[Projection])> {
    match part.clauses.last()? {
        Clause::Return { items, .. } => Some((part.clauses.as_slice(), items.as_slice())),
        _ => None,
    }
}

/// The `__` namespace reservation (OPLANE_REQ-00328162): no user-authored
/// output name (alias) may fall in the internal `__` namespace on an
/// optimized path. The match sink and the aggregate folds are those paths —
/// each declines a colliding alias so the ordinary projection, which treats
/// every name as a user column, answers it. Parked `ORDER BY` keys are not a
/// reason to decline: their prefix is chosen to miss every result column
/// (`super::order::OrderKeys`).
pub(crate) fn projection_collides_with_internal_names(items: &[Projection]) -> bool {
    items
        .iter()
        .enumerate()
        .any(|(index, item)| is_internal_column(&item.output_name(index)))
}

/// Whether two items resolve to the same output column name.
///
/// The front-end's `ColumnNameConflict` check compares parser-level names
/// (verbatim source text), while [`Projection::output_name`] canonicalizes —
/// so `n.name` and `` n.`name` `` pass that check yet resolve alike. A path
/// that writes items over one row by name would collapse them; the match sink
/// declines such a projection and leaves it to the ordinary projection.
pub(crate) fn projection_repeats_output_name(items: &[Projection]) -> bool {
    let mut seen = HashSet::new();
    items
        .iter()
        .enumerate()
        .any(|(index, item)| !seen.insert(item.output_name(index)))
}

/// The result columns of a `RETURN`/`WITH` item list: the names its `*`
/// item expands, followed by every non-star item's output name. `star` is
/// called only when the list has a `*` item, so each caller picks the
/// expansion source (the first row's visible keys, the declared scope for
/// an empty table, the `WITH`'s carried-over scope). Dedup-preserving: the
/// first occurrence wins, so an explicit item repeating a star name keeps
/// the star's place.
///
/// The one implementation of that policy: the projection's result columns
/// ([`super::project::projection_result_columns`]) and the `CALL { … }`
/// export set ([`super::call::call_export_columns`]) both call it, so a star
/// can never silently drop its sibling items.
pub(crate) fn return_columns(
    items: &[Projection],
    star: impl FnOnce() -> Vec<String>,
) -> Vec<String> {
    let mut columns = if has_star_item(items) {
        star()
    } else {
        Vec::new()
    };
    for (index, item) in items.iter().enumerate() {
        if is_star_item(item) {
            continue;
        }
        let name = item.output_name(index);
        if !columns.contains(&name) {
            columns.push(name);
        }
    }
    columns
}

/// The names a `CALL { … }` clause reads from the enclosing row, or `None`
/// when its scope reads the whole row (the naked `CALL { … }` and
/// `CALL (*) { … }` forms). The one statement of that rule, at the
/// granularity both liveness walks need: the `UNWIND` source strip asks
/// whether a given column is among them ([`super::unwind`]), the expression
/// liveness pass takes the whole set ([`super::pushdown::live_from`]).
pub(crate) fn call_scope_reads(scope: &CallScope) -> Option<&[SmallName]> {
    match scope {
        CallScope::Vars(vars) => Some(vars),
        CallScope::None | CallScope::Wildcard => None,
    }
}

/// Refill `out` with the row's named columns, cloned — the one spelling of
/// the named-column read, beside the [`result_column`] invariant it
/// asserts. A caller that owns a buffer across rows refills it; one that
/// needs a fresh vector wraps this.
pub(crate) fn fill_columns<'n>(
    row: &Row,
    names: impl IntoIterator<Item = &'n str>,
    out: &mut Vec<Value>,
) {
    out.clear();
    out.extend(
        names
            .into_iter()
            .map(|name| result_column(row, name).clone()),
    );
}

/// The executor's one scope carrier: the bindings an importing body or
/// VALUE definitions keep visible across the clauses that run under
/// them, the VALUE definitions' own names, and the star exclusion those
/// names carry past projection boundaries. Empty and absent mean the
/// same thing at every consumer — the entries gate on [`Self::is_empty`]
/// and thread `Option<&Self>` — and the exclusion is always a subset of
/// `value_names` ([`eval_value_defs`] seeds both together and every
/// advance derives from the names), so "no VALUE names" carries "nothing
/// excluded" as a fact of the value. All three sets are private: every
/// read rides an accessor and every mutation a scope-owned operation,
/// so the subset invariant and the precedence rules are enforced here,
/// never restated at a call site.
#[derive(Clone, Default)]
pub(crate) struct ExecScope {
    bindings: Row,
    value_names: HashSet<String>,
    star_excluded: HashSet<String>,
}

impl ExecScope {
    pub(crate) fn is_empty(&self) -> bool {
        self.bindings.is_empty() && self.value_names.is_empty() && self.star_excluded.is_empty()
    }

    /// The bindings the scope keeps visible across the clauses that run
    /// under it — read by the projections and carries that re-attach
    /// them; every mutation is a scope-owned operation
    /// ([`Self::adopt_imports`], [`Self::enter_stage`]).
    pub(crate) fn bindings(&self) -> &Row {
        &self.bindings
    }

    /// The VALUE definitions' own names — the names whose bindings the
    /// scope-constant row ([`Self::value_consts_row`]) carries.
    pub(crate) fn value_names(&self) -> &HashSet<String> {
        &self.value_names
    }

    /// The star exclusion the VALUE names carry past projection
    /// boundaries — always a subset of [`Self::value_names`], advanced
    /// only by the scope's own WITH-boundary operations
    /// ([`Self::advance_for_with`],
    /// [`Self::advance_exclusion_for_with`], [`Self::for_next_stage`]).
    pub(crate) fn star_excluded(&self) -> &HashSet<String> {
        &self.star_excluded
    }

    /// Adopt `imports` into the scope: a binding already present is the
    /// body's own value and wins — the scope row loses to the stage's
    /// VALUE bindings. The one home of that precedence, so no caller
    /// reaches through the bindings row to re-state it.
    pub(crate) fn adopt_imports(&mut self, imports: &Row) {
        carry_into_row(&mut self.bindings, imports);
    }

    /// The VALUE definitions' own bindings as the scope-constant row the
    /// predicate compilers and the candidate funnel read — the empty row
    /// when no VALUE name carries a binding (no scope constants), which
    /// is the row every scope-free consumer already spells.
    pub(crate) fn value_consts_row(&self) -> Row {
        let mut out = Row::new();
        for name in &self.value_names {
            if let Some(val) = self.bindings.get(name) {
                out.insert(name.clone(), val.clone());
            }
        }
        out
    }

    /// The NEXT stage's scope: the same bindings and VALUE names, the
    /// exclusion recomputed over what this stage exported — the one
    /// star-exclusion relation ([`star_excluded_beyond`]).
    pub(crate) fn for_next_stage(&self, exported: &[String]) -> Self {
        Self {
            bindings: self.bindings.clone(),
            value_names: self.value_names.clone(),
            star_excluded: star_excluded_beyond(&self.value_names, exported),
        }
    }

    /// This scope with one shadowed name dropped: a `FOREACH` loop
    /// variable's or a scoped expression's own spelling is the body's,
    /// never the enclosing definition's.
    pub(crate) fn without_shadowed(&self, shadowed: &SmallName) -> Self {
        let mut next = self.clone();
        shadowed.with_str(|name| {
            next.bindings.shift_remove(name);
            next.value_names.remove(name);
            next.star_excluded.remove(name);
        });
        next
    }

    /// The one VALUE-seeding prelude every stage, part and nested-body
    /// seam runs: evaluate `defs` over `base` into this scope, then
    /// carry the scope's bindings into `rows` (a binding already present
    /// is the row's own value and wins). Each seam supplies only its
    /// base row — a UNION part enters the same way over a clone of the
    /// stage's scope.
    pub(crate) fn enter_stage(
        &mut self,
        graph: &ExecGraph<'_>,
        defs: &[ValueClause],
        base: &Row,
        params: &BTreeMap<String, Value>,
        rows: &mut [Row],
    ) -> Result<()> {
        eval_value_defs(graph, defs, base, params, self)?;
        self.carry_into(rows);
        Ok(())
    }

    /// Evaluate this level's VALUE `defs` into the scope over its own
    /// bindings with `imports` beneath them (a scope binding wins; the
    /// empty row beneath none — the layering helper's own no-op) — the
    /// shared half of every entry ladder: [`Self::under`]'s
    /// scope-producing tail and [`Self::enter_defs_over_seed`]'s driving
    /// base both end here, so the clone-evaluate-carry spelling is never
    /// re-stated at an entry. The scope itself never adopts `imports`:
    /// whether the importing row becomes the resulting scope's own
    /// bindings is the caller's policy ([`Self::adopt_imports`], applied
    /// ahead of this call).
    pub(crate) fn enter_defs(
        &mut self,
        graph: &ExecGraph<'_>,
        imports: &Row,
        defs: &[ValueClause],
        params: &BTreeMap<String, Value>,
        rows: &mut [Row],
    ) -> Result<()> {
        if defs.is_empty() {
            return Ok(());
        }
        let mut base = self.bindings.clone();
        carry_into_row(&mut base, imports);
        self.enter_stage(graph, defs, &base, params, rows)
    }

    /// The scope a clause list runs under, prepared the one way every
    /// stage and UNION part entry shares: the parent scope cloned, the
    /// importing scope row's bindings adopted ([`Self::adopt_imports`] —
    /// never over a bound name), and the list's own VALUE definitions
    /// evaluated over the resulting working record into `seeds` — the
    /// same [`Self::enter_defs`] ladder half the stage entry above ends
    /// in. Every stage and UNION part entry rides this one derivation —
    /// never `seeds.first()` — so empty and multi-row NEXT stages see
    /// the exact scope constants.
    pub(crate) fn under(
        graph: &ExecGraph<'_>,
        parent: &Self,
        imports: Option<&Row>,
        defs: &[ValueClause],
        params: &BTreeMap<String, Value>,
        seeds: &mut [Row],
    ) -> Result<Self> {
        let mut scope = parent.clone();
        if let Some(imports) = imports {
            scope.adopt_imports(imports);
        }
        scope.enter_defs(graph, crate::ctx::empty_row(), defs, params, seeds)?;
        Ok(scope)
    }

    /// Evaluate this level's VALUE `defs` into the scope over the seeds'
    /// own driving row (the first seed — the row the definitions'
    /// expressions read) with the scope's bindings above it, carrying
    /// the results into every seed — the subquery fold's stage and part
    /// preludes and the streamed read entry's stage step. Unlike
    /// [`Self::under`] the driving row is a base, never an import: the
    /// scope does not adopt it. The seed crosses as a clone only when
    /// definitions exist — the guard lives here once, never at a caller.
    pub(crate) fn enter_defs_over_seed(
        &mut self,
        graph: &ExecGraph<'_>,
        defs: &[ValueClause],
        params: &BTreeMap<String, Value>,
        rows: &mut [Row],
    ) -> Result<()> {
        if defs.is_empty() {
            return Ok(());
        }
        let base = rows.first().cloned().unwrap_or_default();
        self.enter_defs(graph, &base, defs, params, rows)
    }

    /// Re-attach the scope's bindings into `rows` — the seeding tail
    /// [`Self::enter_stage`] ends in, read by the seams that carry
    /// without evaluating (a NEXT stage's seeds, a body scope's row).
    pub(crate) fn carry_into(&self, rows: &mut [Row]) {
        if !self.bindings.is_empty() {
            carry_scope_bindings(rows, &self.bindings);
        }
    }

    /// The WITH-boundary star-exclusion advance as the one operation
    /// that keeps every copy of the set in step: recompute the exclusion
    /// ([`advance_star_excluded_for_with`]) and re-publish it to the
    /// graph's active value frame — the clause loop's scope and the
    /// frame the expression evaluator reads cannot diverge when this is
    /// the only mutator of either.
    pub(crate) fn advance_for_with(&mut self, graph: &ExecGraph<'_>, items: &[Projection]) {
        if self.value_names.is_empty() {
            return;
        }
        advance_star_excluded_for_with(&mut self.star_excluded, &self.value_names, items);
        graph.update_top_star_excluded(&self.star_excluded);
    }

    /// The same WITH-boundary advance without the frame re-publish —
    /// the streaming chain's classification-time twin of
    /// [`Self::advance_for_with`]: the chain classifies its stages
    /// before any of them runs, so it steps its working copy's exclusion
    /// here and leaves the re-publish to the runs.
    pub(crate) fn advance_exclusion_for_with(&mut self, items: &[Projection]) {
        advance_star_excluded_for_with(&mut self.star_excluded, &self.value_names, items);
    }

    /// This scope as the typed active-frame value — the named pair
    /// ([`ActiveValueFrame`]) the evaluator's stack and the per-row
    /// constructions read, never two positional sets a call site could
    /// transpose.
    fn frame(&self) -> ActiveValueFrame {
        ActiveValueFrame {
            value_names: self.value_names.clone(),
            star_excluded: self.star_excluded.clone(),
        }
    }

    /// Publish this scope as the graph's active VALUE frame — the one
    /// boundary every publisher rides (the clause loop, the streaming
    /// stages and parts, the seeding prelude): the pair crosses typed
    /// and named, and "no VALUE names" publishes no frame at all
    /// (`ActiveValueStack::push`'s no-op guard). The guard borrows the
    /// graph, never this scope.
    pub(crate) fn publish<'g>(&self, graph: &'g ExecGraph<'_>) -> ValueScopeGuard<'g> {
        graph.push_value_scope(self.frame())
    }

    fn lifted_parts(
        value_names: &HashSet<String>,
        star_excluded: &HashSet<String>,
        row: &Row,
    ) -> Self {
        if value_names.is_empty() {
            return Self::default();
        }
        let mut bindings = Row::new();
        for name in value_names {
            if let Some(value) = row.get(name) {
                bindings.insert(name.clone(), value.clone());
            }
        }
        Self {
            bindings,
            value_names: value_names.clone(),
            star_excluded: star_excluded.clone(),
        }
    }

    /// The scope `value_names` names, its bindings lifted off `row`: the
    /// one per-row construction an operator (a `WHEN` arm's driving row)
    /// and a nested-body entry (the expression evaluator's active frame)
    /// build a row-derived scope through — the frame arrives as the
    /// typed value it is, never raw name sets at the call site.
    pub(crate) fn lifted(frame: &ActiveValueFrame, row: &Row) -> Self {
        Self::lifted_parts(&frame.value_names, &frame.star_excluded, row)
    }

    /// [`Self::lifted`] over this scope's own names and exclusion — a
    /// `WHEN` arm's per-row scope from the enclosing one, without cloning
    /// an intermediate [`ActiveValueFrame`].
    pub(crate) fn lifted_from(&self, row: &Row) -> Self {
        Self::lifted_parts(&self.value_names, &self.star_excluded, row)
    }
}

/// The one star-exclusion relation: the VALUE names `visible` does not
/// carry — the set a projection boundary leaves excluded. Read by the
/// WITH-boundary advance ([`advance_star_excluded_for_with`], whose
/// `visible` is the boundary's kept names) and the NEXT-stage scope
/// ([`ExecScope::for_next_stage`], whose `visible` is the stage's
/// exported columns).
fn star_excluded_beyond(value_names: &HashSet<String>, visible: &[String]) -> HashSet<String> {
    value_names
        .iter()
        .filter(|name| !visible.iter().any(|kept| kept == *name))
        .cloned()
        .collect()
}

/// The WITH-boundary star-exclusion advance, as the pure relation both
/// exclusion owners read: a `WITH` without `*` keeps exactly its items'
/// names visible, one with `*` keeps every currently-visible binding
/// plus its explicit items — so only an explicitly projected VALUE name
/// ever leaves the exclusion. The clause loop wraps it with the frame
/// re-publish ([`ExecScope::advance_for_with`]); the streaming stage
/// chain advances its own working set with it
/// ([`ExecScope::advance_exclusion_for_with`]).
fn advance_star_excluded_for_with(
    star_excluded: &mut HashSet<String>,
    value_names: &HashSet<String>,
    items: &[Projection],
) {
    if value_names.is_empty() {
        return;
    }
    let projected = projection_names(items);
    let visible: Vec<String> = if has_star_item(items) {
        value_names
            .iter()
            .filter(|name| !star_excluded.contains(*name))
            .cloned()
            .chain(projected)
            .collect()
    } else {
        projected
    };
    *star_excluded = star_excluded_beyond(value_names, &visible);
}

/// The one shared empty name set — the empty spelling of every set-typed
/// optional fact ([`ProjectionClass::new`](super::classification::ProjectionClass::new)'s
/// star exclusion, the test constructions' bare groups, the degenerate
/// residual's scope): an empty set means "nothing excluded/kept" at
/// every reader, so the fact carries the set and this is the one empty
/// it can point at.
pub(crate) fn empty_name_set() -> &'static HashSet<String> {
    static EMPTY: std::sync::OnceLock<HashSet<String>> = std::sync::OnceLock::new();
    EMPTY.get_or_init(HashSet::new)
}

pub(crate) fn eval_value_defs(
    graph: &ExecGraph<'_>,
    defs: &[ValueClause],
    base_row: &Row,
    params: &BTreeMap<String, Value>,
    scope: &mut ExecScope,
) -> Result<()> {
    if defs.is_empty() {
        return Ok(());
    }
    for clause in defs {
        // The evaluation row, built once per definition clause as the
        // base row with the scope's bindings carried in — the base row's
        // value wins a name collision, the scope's bindings fill the
        // names it has not, the one precedence [`carry_into_row`] spells
        // — and dropped with the clause: the scope's bindings are the
        // one authority every evaluated binding lands in, so no second
        // row is kept in step by hand.
        let mut working = base_row.clone();
        carry_into_row(&mut working, &scope.bindings);
        let mut evaluated = Vec::with_capacity(clause.bindings.len());
        {
            let _guard = scope.publish(graph);
            for binding in &clause.bindings {
                let value = crate::eval::eval(graph, &working, &binding.expr, params)?;
                evaluated.push((binding.name.to_string(), value));
            }
        }
        for (name, value) in evaluated {
            scope.bindings.insert(name.clone(), value);
            scope.value_names.insert(name.clone());
            scope.star_excluded.insert(name);
        }
    }
    Ok(())
}

/// Whether the driving `row` carries nothing but this VALUE scope's
/// constants — the kernel and scan-filter entry gates' one proof (the
/// row is the scope's, so the clause's pattern matching starts
/// unbound). An empty row trivially qualifies; a row with any binding
/// the constants do not carry disqualifies.
pub(crate) fn seed_is_scope_only(row: &Row, scope: ValueScope<'_>) -> bool {
    row.is_empty()
        || scope
            .consts()
            .is_some_and(|sc| row.iter().all(|(k, v)| sc.get(k) == Some(v)))
}

/// The row's user-visible keys: every key the executor did not synthesize.
pub(crate) fn visible_keys(graph: &ExecGraph<'_>, row: &Row) -> Vec<String> {
    visible_keys_where(graph, row, |_| true)
}

/// The row's user-visible keys minus the star-excluded VALUE bindings —
/// the one visible-key walk over the exclusion, with an empty exclusion
/// set expressing "nothing excluded" as plainly as an absent one.
pub(crate) fn visible_keys_excluding(
    graph: &ExecGraph<'_>,
    row: &Row,
    excluded: &HashSet<String>,
) -> Vec<String> {
    visible_keys_where(graph, row, |k| !excluded.contains(k))
}

/// The one visible-key walk, parameterized by the per-key keep policy:
/// every reader — the plain walk ([`visible_keys`]), the star exclusion
/// ([`visible_keys_excluding`]) and the star DISTINCT pass's kept-column
/// list ([`star_distinct_columns`]) — is this walk plus its own
/// predicate, never a re-spelled keys/internality/collect chain.
fn visible_keys_where(
    graph: &ExecGraph<'_>,
    row: &Row,
    mut keep: impl FnMut(&str) -> bool,
) -> Vec<String> {
    row.keys()
        .filter(|k| !graph.is_internal_key(k) && keep(k))
        .cloned()
        .collect()
}

/// The one star-row keep relation: whether one incoming binding survives
/// a `*` projection — not star-excluded, or named by `kept` (the
/// explicit items' output names; at the row-assembly site, the
/// subclause-named bindings the parked sort keys and trailing filter
/// still read). The star DISTINCT key set, the star output row and the
/// finish tail's star retain are its readers.
pub(crate) fn star_keeps_binding(
    name: &str,
    excluded: &HashSet<String>,
    kept: &HashSet<String>,
) -> bool {
    !excluded.contains(name) || kept.contains(name)
}

/// The star DISTINCT pass's key columns: the row's user-visible kept
/// bindings, then the explicit items' output names not already among
/// them — [`star_keeps_binding`] as the ordered column list the
/// first-seen pass keys on.
pub(crate) fn star_distinct_columns(
    graph: &ExecGraph<'_>,
    row: &Row,
    excluded: &HashSet<String>,
    out_names: &[String],
) -> Vec<String> {
    let kept: HashSet<String> = out_names.iter().cloned().collect();
    let mut columns = visible_keys_where(graph, row, |k| star_keeps_binding(k, excluded, &kept));
    for name in out_names {
        if !columns.contains(name) {
            columns.push(name.clone());
        }
    }
    columns
}

/// The seed row of a nested body that sees the enclosing row as its whole
/// scope — the implicit-import forms `CALL { … }`, `CALL (*) { … }` and the
/// expression subqueries `EXISTS { … }` / `COUNT { … }` / `COLLECT { … }`:
/// the enclosing row without the clause engine's internal columns. A
/// `__`-prefixed slot (the match sink's parked `__ord*` sort keys, the
/// `__agg_*` seeds, other clause temporaries) describes the *enclosing*
/// clause and never the body's own state; a body that inherited one reads
/// it as its own and skips items it never evaluated.
///
/// Not for the imperative bodies (`exec_conditional`'s CIP-135 `WHEN`/
/// `ELSE` branches, `exec_foreach`'s per-element body): they run on the
/// caller's row unchanged — a sink projection only ever feeds the clause
/// immediately after its MATCH, so a `Conditional`/`Foreach` body can never
/// receive sink-parked `__ord*`/`__agg_*` rows, and no strip is needed.
pub(crate) fn nested_seed_row(graph: &ExecGraph<'_>, row: &Row) -> Row {
    let mut seed = row.clone();
    seed.retain(|name, _| !graph.is_internal_key(name));
    seed
}

/// Insert-if-absent so an existing binding wins — the one precedence
/// spelling: the row side ([`carry_scope_bindings`], over many rows) and
/// the scope side ([`ExecScope::adopt_imports`], into the scope's own
/// bindings) are the same policy, never twins re-stated per site.
fn carry_into_row(row: &mut Row, scope: &Row) {
    for (name, value) in scope {
        row.entry(name.clone()).or_insert_with(|| value.clone());
    }
}

/// Re-attach the importing-subquery scope bindings a `WITH` projection
/// dropped: a binding already present in the row is the body's own value
/// and wins — [`carry_into_row`] over each row. The keep-visible half of
/// the importing-subquery scope policy (the seed half is
/// [`nested_seed_row`]), shared by the `WITH` arm and the `CALL { … }`
/// NEXT-stage recursion — [`ExecScope::adopt_imports`] is the scope-side
/// twin of the same precedence.
pub(crate) fn carry_scope_bindings(rows: &mut [Row], scope: &Row) {
    for row in rows {
        carry_into_row(row, scope);
    }
}

/// Fold a write clause's effects back into the rows that drove it: a bound
/// entity the write updated is re-read from the store, and one the write
/// deleted becomes an **empty tombstone** — the same id, no labels, no
/// properties (a returned deleted node renders `()`).
/// The tombstone keeps the identity a later pattern needs: the clause
/// engine still matches a deleted-but-bound variable through it
/// (`node_ok`'s snapshot path), while a fresh scan of the store finds
/// nothing. A deleted entity is never refetched.
pub(crate) fn refresh_rows(graph: &ExecGraph<'_>, rows: &mut [Row]) -> Result<()> {
    for row in rows {
        let keys: Vec<_> = row.keys().cloned().collect();
        for k in keys {
            match row.get(&k) {
                Some(Value::Node(n)) => {
                    if let Some(fresh) = graph.node(n.id)? {
                        row.insert(k, Value::from_node(fresh));
                    } else if graph.is_deleted_node(n.id) {
                        row.insert(
                            k,
                            Value::from_node(relate_core::Node {
                                id: n.id,
                                labels: Arc::new(Vec::new()),
                                properties: relate_core::PropertyMap::share(BTreeMap::new()),
                            }),
                        );
                    }
                }
                Some(Value::Relationship(r)) => {
                    if let Some(fresh) = graph.rel(r.id) {
                        row.insert(k, Value::from_relationship(fresh));
                    } else if graph.is_deleted_rel(r.id) {
                        // Same tombstone contract as the node arm above: the
                        // identity survives (id, endpoints, type — what a
                        // later pattern matches on), the properties do not.
                        // A property read on the tombstone — `r.since` or
                        // the `r {.*}` projection — raises the one
                        // DeletedEntityAccess rejection, never the pre-delete
                        // map and never a silent `{}`.
                        row.insert(
                            k,
                            Value::from_relationship(relate_core::Relationship {
                                id: r.id,
                                start: r.start,
                                end: r.end,
                                rel_type: r.rel_type.clone(),
                                properties: relate_core::PropertyMap::share(BTreeMap::new()),
                            }),
                        );
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}
