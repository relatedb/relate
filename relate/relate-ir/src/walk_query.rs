//! Clause-tree walkers over the planner IR.
//!
//! [`walk_query`] is the clause-tree counterpart of the expression walkers
//! in [`crate::walk`]: it descends into nested queries (`CALL { … }`,
//! `WHEN` branches, `FOREACH` bodies, `NEXT` stages and the
//! pattern/subquery variants [`Expr::children`] skips) with exhaustive
//! matches, so a new clause or expression variant fails compilation here
//! instead of silently skipping a subtree.
//!
//! The internal walks thread [`ControlFlow`] through the visitor's
//! expression callback: a [`Break`](ControlFlow::Break) stops the whole
//! descent at the first expression that answers, so an early-exit probe
//! (`Expr::any_deep`) never walks past its hit. The public entries keep
//! their `()`-returning callbacks — they adapt onto the visitor,
//! continuing through every expression, and discard the flow.

use std::collections::HashSet;
use std::ops::ControlFlow;

use relate_names::SmallName;

use crate::search::SearchSpec;
use crate::walk::{each_label_expr_child, path_pattern_mentions};
use crate::Bearing;
use crate::{
    conditional_arm_bodies, Clause, Expr, LabelExpr, OrderItem, PathPattern, Projection, Query,
    RemoveItem, SetItem,
};

mod pattern;

mod clause;

pub(crate) use clause::call_import_vars;
pub(crate) use clause::clause_patterns;
pub use clause::clause_read_vars;
use pattern::for_each_payload_field;
pub use pattern::{
    any_pattern_payload, pattern_anchor_variables, pattern_node_anchor_variables,
    patterns_share_an_anchor, walk_pattern_elements, walk_pattern_payloads, PatternPayload,
};

/// The syntactic role an expression occupies for a consumer that must tell
/// a value the statement reads from a name it writes (ADR-0363 decision 13):
/// [`ExprRole::Read`] is every expression evaluated against incoming rows;
/// [`ExprRole::WriteTarget`] is a `SET`/`REMOVE` target and every payload
/// expression of a `CREATE`/`MERGE` target pattern.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExprRole {
    Read,
    WriteTarget,
}

/// The clause-tree walk's one visitor: the four callbacks the descent
/// fires, each with its no-op default, so the whole chain threads one
/// argument (besides the nesting it reports) instead of a positional
/// callback list, and a walk that needs one callback implements one
/// method.
pub(crate) trait ClauseVisitor<'a> {
    /// Every clause, with its own nesting: `false` for the list's
    /// top-level clauses, `true` for every clause inside a `CALL { … }`
    /// body, a `WHEN` branch, a `FOREACH` body or an expression
    /// subquery.
    fn on_clause(&mut self, _clause: &'a Clause, _nested: bool) {}

    /// Every expression, with its syntactic role. A
    /// [`Break`](ControlFlow::Break) stops the whole descent — this walk
    /// and every clause walk above it — at the first expression that
    /// answers, the early-exit seam [`Expr::any_deep`](crate::Expr::any_deep)
    /// rides.
    fn on_expr(&mut self, _expr: &'a Expr, _role: ExprRole) -> ControlFlow<()> {
        ControlFlow::Continue(())
    }

    /// Every VALUE binding name.
    fn on_binding(&mut self, _name: &SmallName) {}

    /// Every VALUE definition clause. A [`Break`](ControlFlow::Break)
    /// stops the whole descent at the first definition that answers —
    /// [`query_any_value_def`]'s presence fold rides it.
    fn on_value_clause(&mut self, _def: &'a crate::ValueClause) -> ControlFlow<()> {
        ControlFlow::Continue(())
    }

    /// Whether the descent continues past a clause's own row-reading
    /// slots: into a `WITH`/`RETURN` projection and its tail, and into
    /// the nested bodies (a `CALL { … }` body, a `WHEN`/`ELSE` arm, a
    /// `FOREACH` body, an expression subquery's body). The per-clause
    /// read enumeration ([`crate::clause_read_vars`]' sink) answers
    /// `false` — a projection's live set is its caller's position
    /// policy and a nested body's reads are its own walk's — every
    /// other visitor keeps the default whole-tree descent.
    fn enters_projections_and_bodies(&self) -> bool {
        true
    }
}

/// The one `()`-returning callback adapter behind every public entry
/// ([`walk_query`], [`walk_value_clauses`], [`walk_clauses`] and
/// [`walk_clauses_with_roles`]): both callbacks run on everything they
/// see, the early-exit flow discarded. It carries the widest signatures
/// — each clause with its own nesting, each expression with its role —
/// and the narrower entries adapt their simpler callbacks onto it,
/// discarding what they do not report, so the forwarding is spelled
/// once.
struct RolesCallbacks<'v, C, E, B> {
    on_clause: &'v mut C,
    on_expr: &'v mut E,
    on_binding: &'v mut B,
}

impl<'v, 'a, C, E, B> ClauseVisitor<'a> for RolesCallbacks<'v, C, E, B>
where
    C: FnMut(&'a Clause, bool),
    E: FnMut(&'a Expr, ExprRole),
    B: FnMut(&SmallName),
{
    fn on_clause(&mut self, clause: &'a Clause, nested: bool) {
        (self.on_clause)(clause, nested);
    }

    fn on_expr(&mut self, expr: &'a Expr, role: ExprRole) -> ControlFlow<()> {
        (self.on_expr)(expr, role);
        ControlFlow::Continue(())
    }

    fn on_binding(&mut self, name: &SmallName) {
        (self.on_binding)(name);
    }
}

/// The one expr-collecting visitor sink: every expression it sees feeds
/// [`crate::expr_vars`]. The pattern-mention walk
/// ([`crate::path_pattern_mentions`], in the name-collection module) and
/// the SET/REMOVE item reads (`clause.rs`) fold through it, so the
/// `ControlFlow` plumbing of a collecting walk is not re-fabricated per
/// consumer.
pub(crate) struct ExprVarSink<'v> {
    pub(crate) out: &'v mut HashSet<String>,
}

impl<'a> ClauseVisitor<'a> for ExprVarSink<'_> {
    fn on_expr(&mut self, expr: &'a Expr, _role: ExprRole) -> ControlFlow<()> {
        crate::expr_vars(expr, self.out);
        ControlFlow::Continue(())
    }
}

/// The per-clause pattern/import fold the clause-tree sinks run: every
/// pattern the clause carries contributes its mentions
/// ([`crate::path_pattern_mentions`]) and a `CALL (vars) { … }` scope
/// clause's import list reads from the enclosing row
/// ([`call_import_vars`]) — into `mentioned`. One spelling behind both
/// [`OuterNameSink`]'s per-clause fold and [`crate::clause_read_vars`]'
/// sink, so the two cannot disagree about what a clause's patterns
/// contribute.
fn fold_clause_mentioned(clause: &Clause, mentioned: &mut HashSet<String>) {
    for path in clause_patterns(clause) {
        path_pattern_mentions(path, mentioned);
    }
    mentioned.extend(call_import_vars(clause).iter().map(SmallName::to_string));
}

/// The one clause-tree visitor behind both subquery-name walks
/// ([`exists_outer_vars`], [`correlated_reads`]): every Read-role
/// expression's variables and every pattern's mentions into `mentioned`,
/// every pattern's bound anchors into `bound` — one collection per kind,
/// filled in the one descent, so the two walks never re-walk the query
/// and never share a set through borrow plumbing.
#[derive(Default)]
struct OuterNameSink {
    mentioned: HashSet<String>,
    bound: HashSet<String>,
}

impl<'a> ClauseVisitor<'a> for OuterNameSink {
    fn on_clause(&mut self, clause: &'a Clause, _nested: bool) {
        // The patterns the clause carries (the one clause→patterns
        // selection) contribute their mentions — and their anchors to
        // `bound`, recorded in the same loop — plus the import list a
        // `CALL (vars) { }` scope clause reads from the enclosing row.
        fold_clause_mentioned(clause, &mut self.mentioned);
        for path in clause_patterns(clause) {
            self.bound.extend(
                pattern_anchor_variables(path)
                    .into_iter()
                    .map(|name| name.to_string()),
            );
        }
    }

    fn on_expr(&mut self, expr: &'a Expr, role: ExprRole) -> ControlFlow<()> {
        if matches!(role, ExprRole::Read) {
            crate::expr_vars(expr, &mut self.mentioned);
        }
        ControlFlow::Continue(())
    }
}

/// Every name a subquery body mentions — the over-approximation
/// documented on [`crate::expr_vars`]. The scan is the canonical clause walk,
/// not a slot list: every Read-role expression (the walk table in this
/// module owns the slot enumeration — a projection's `group_by`, a
/// CALL's `where`, a search spec, a `SET` value, and the UNION arms,
/// `NEXT` stages and nested bodies a hand-enumerated parts walk cannot
/// reach), plus every name a clause's patterns mention
/// ([`crate::path_pattern_mentions`]: a pattern's names are values the
/// expression needs from the surrounding row, `expr_vars`' documented
/// rule — a `CREATE`/`MERGE` target pattern included, whose WriteTarget
/// payload the Read filter skips by design).
///
/// The sink is typed and ordered: a [`BTreeSet`] of [`SmallName`], so a
/// caller reads names in the one deterministic (text) order and never
/// re-parses a `String` back into a name.
pub fn exists_outer_vars(query: &Query, out: &mut std::collections::BTreeSet<SmallName>) {
    let mut sink = OuterNameSink::default();
    let _ = walk_query_at(query, false, &mut sink);
    out.extend(sink.mentioned.iter().map(|name| SmallName::from_name(name)));
}

/// The names a subquery body **correlates** on: every name it reads or
/// mentions ([`exists_outer_vars`]) minus the names its own patterns bind
/// ([`pattern_anchor_variables`] per [`clause_patterns`]) — the one IR fact
/// behind a caller that must hand a body's enclosing row the columns it
/// reads without pre-binding what it binds for itself (an aggregating
/// projection's seed; REL8-2023 issue 64). One descent collects both
/// sides: the visitor that fills `mentioned` records every pattern's
/// anchors in `bound` beside their mentions, so the difference is a set
/// subtraction — never a second walk of the same query.
pub fn correlated_reads(query: &Query, out: &mut HashSet<String>) {
    let mut sink = OuterNameSink::default();
    let _ = walk_query_at(query, false, &mut sink);
    out.extend(
        sink.mentioned
            .into_iter()
            .filter(|name| !sink.bound.contains(name)),
    );
}

/// The one early-exit policy's fold: run `enumerate`'s visit callback
/// for every item until `step` answers [`Break`](ControlFlow::Break) —
/// one spelling for the "invoke each child until one answers" pattern
/// every guarded descent in this module rides, so no call site
/// re-decides how to carry the accumulated flow.
fn until_break<T>(
    enumerate: impl FnOnce(&mut dyn FnMut(T)),
    mut step: impl FnMut(T) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let mut flow = ControlFlow::Continue(());
    enumerate(&mut |item| {
        if flow.is_continue() {
            flow = step(item);
        }
    });
    flow
}

/// Pre-order walk over a statement's clause tree.
///
/// `on_clause` sees every clause, `on_expr` every expression and
/// `on_binding` every VALUE definition binding name in the statement:
/// UNION-arm `parts`, `NEXT` stages, `CALL { … }` subqueries,
/// `WHEN` branches, `FOREACH` bodies and the queries inside expression
/// subqueries (`EXISTS`/`COUNT`/`COLLECT { … }`) are all descended into.
/// The matches are exhaustive over [`Clause`], [`crate::PatternElement`] and the
/// item enums, so a new variant fails compilation here instead of
/// silently skipping a subtree the way an [`Expr::children`] fold skips the
/// pattern/subquery variants.
pub fn walk_query<'a>(
    query: &'a Query,
    on_clause: &mut impl FnMut(&'a Clause),
    on_expr: &mut impl FnMut(&'a Expr),
    on_binding: &mut impl FnMut(&SmallName),
) {
    let _ = walk_query_at(
        query,
        false,
        &mut RolesCallbacks {
            on_clause: &mut |clause: &'a Clause, _nested: bool| on_clause(clause),
            on_expr: &mut |expr: &'a Expr, _role: ExprRole| on_expr(expr),
            on_binding,
        },
    );
}

fn walk_value_clauses_at<'a, V: ClauseVisitor<'a>>(
    value_defs: &'a [crate::ValueClause],
    visitor: &mut V,
) -> ControlFlow<()> {
    for value_clause in value_defs {
        visitor.on_value_clause(value_clause)?;
        for binding in &value_clause.bindings {
            visitor.on_binding(&binding.name);
            walk_expr(&binding.expr, ExprRole::Read, visitor)?;
        }
    }
    ControlFlow::Continue(())
}

pub fn walk_value_clauses<'a>(
    value_defs: &'a [crate::ValueClause],
    on_clause: &mut impl FnMut(&'a Clause),
    on_expr: &mut impl FnMut(&'a Expr),
    on_binding: &mut impl FnMut(&SmallName),
) {
    let _ = walk_value_clauses_at(
        value_defs,
        &mut RolesCallbacks {
            on_clause: &mut |clause: &'a Clause, _nested: bool| on_clause(clause),
            on_expr: &mut |expr: &'a Expr, _role: ExprRole| on_expr(expr),
            on_binding,
        },
    );
}

/// The visitor behind both VALUE-definition traversals: the clause sink
/// alone, so every other callback stays at its no-op default.
struct ValueDefSink<'v, F> {
    visit: &'v mut F,
}

impl<'v, 'a, F> ClauseVisitor<'a> for ValueDefSink<'v, F>
where
    F: FnMut(&'a crate::ValueClause) -> ControlFlow<()>,
{
    fn on_value_clause(&mut self, def: &'a crate::ValueClause) -> ControlFlow<()> {
        (self.visit)(def)
    }
}

/// The whole-tree VALUE-definition traversal, early-exit: `visit` runs
/// on every VALUE definition clause the exhaustive clause-tree descent
/// reaches — the query's own and its parts' lists, every `NEXT` stage's,
/// and every nested body's (a `CALL { … }` body, a `WHEN`/`ELSE` arm, a
/// `FOREACH` body, an expression subquery, at any depth) — and a
/// [`Break`](ControlFlow::Break) stops the whole descent at the first
/// definition that answers, so a presence probe never walks past its
/// hit. The clause-variant descent lives in the walk table
/// ([`walk_query_at`]/[`walk_clauses_at`]), never hand-matched here: a
/// nesting position the table gains surfaces here the same day.
pub(crate) fn walk_query_value_defs<'a>(
    query: &'a Query,
    visit: &mut impl FnMut(&'a crate::ValueClause) -> ControlFlow<()>,
) -> ControlFlow<()> {
    walk_query_at(query, false, &mut ValueDefSink { visit })
}

/// [`walk_query_value_defs`] over a clause list, for plan shapes that
/// store clauses directly rather than as a [`Query`] (e.g. a logical
/// plan's parts): every VALUE definition clause the clause-tree descent
/// reaches from `clauses` — every nested body's, at any depth. A bare
/// clause list carries no VALUE definitions of its own, so the descent
/// is the whole traversal.
pub fn walk_clauses_value_defs<'a>(
    clauses: &'a [Clause],
    visit: &mut impl FnMut(&'a crate::ValueClause) -> ControlFlow<()>,
) -> ControlFlow<()> {
    walk_clauses_at(clauses, false, &mut ValueDefSink { visit })
}

/// Whether any VALUE definition sits anywhere in `query` — the presence
/// fold over [`walk_query_value_defs`]' one traversal: its own stage and
/// part lists, every `NEXT` stage's, and every nested body's, at any
/// depth. The VALUE-presence classifiers read this one answer instead of
/// hand-matching clause variants.
pub fn query_any_value_def(query: &Query) -> bool {
    walk_query_value_defs(query, &mut |_| ControlFlow::Break(())).is_break()
}

/// The nesting-aware walk over one query: `nested` is the caller's context
/// (a `CALL { … }` body, a `WHEN` branch or an expression subquery is
/// nested), and every clause callback receives the clause's own nesting as
/// data — never derived from the callback order. The crate-internal
/// visitor seam: the adapters and sinks in this module and the
/// name-collection visitors (`walk/vars.rs`) ride it directly.
pub(crate) fn walk_query_at<'a, V: ClauseVisitor<'a>>(
    query: &'a Query,
    nested: bool,
    visitor: &mut V,
) -> ControlFlow<()> {
    // `NEXT` is a statement stage, not a nested body: every stage of the
    // chain walks at the head's own nesting, through the one stage cursor
    // (`Query::stages`), never a hand-rolled `while let` loop per stage.
    for stage in query.stages() {
        walk_value_clauses_at(&stage.value_defs, visitor)?;
        for part in &stage.parts {
            walk_value_clauses_at(&part.value_defs, visitor)?;
            walk_clauses_at(&part.clauses, nested, visitor)?;
        }
    }
    ControlFlow::Continue(())
}

/// [`walk_query`] over a clause list, for plan shapes that store clauses
/// directly rather than as a [`Query`] (e.g. a logical plan's parts).
pub fn walk_clauses<'a>(
    clauses: &'a [Clause],
    on_clause: &mut impl FnMut(&'a Clause),
    on_expr: &mut impl FnMut(&'a Expr),
    on_binding: &mut impl FnMut(&SmallName),
) {
    let _ = walk_clauses_at(
        clauses,
        false,
        &mut RolesCallbacks {
            on_clause: &mut |clause: &'a Clause, _nested: bool| on_clause(clause),
            on_expr: &mut |expr: &'a Expr, _role: ExprRole| on_expr(expr),
            on_binding,
        },
    );
}

/// [`walk_clauses`] with each expression's [`ExprRole`], reporting each
/// clause with a `nested` flag: `false` for the top-level clauses of
/// `clauses`, `true` for every clause inside a `CALL { … }` body, a `WHEN`
/// branch, a `FOREACH` body or an expression subquery.
pub fn walk_clauses_with_roles<'a>(
    clauses: &'a [Clause],
    on_clause: &mut impl FnMut(&'a Clause, bool),
    on_expr: &mut impl FnMut(&'a Expr, ExprRole),
    on_binding: &mut impl FnMut(&SmallName),
) {
    let _ = walk_clauses_at(
        clauses,
        false,
        &mut RolesCallbacks {
            on_clause,
            on_expr,
            on_binding,
        },
    );
}

/// The one clause-list walk: `nested` is the list's own context, and the
/// nested bodies it descends into pass `true`.
fn walk_clauses_at<'a, V: ClauseVisitor<'a>>(
    clauses: &'a [Clause],
    nested: bool,
    visitor: &mut V,
) -> ControlFlow<()> {
    for clause in clauses {
        visitor.on_clause(clause, nested);
        match clause {
            Clause::Match {
                patterns,
                where_clause,
                search,
                ..
            } => {
                for pattern in patterns {
                    walk_pattern(pattern, ExprRole::Read, visitor)?;
                }
                if let Some(where_clause) = where_clause {
                    walk_expr(where_clause, ExprRole::Read, visitor)?;
                }
                if let Some(search) = search {
                    // The window split's score half rides the SEARCH
                    // clause and reads exactly like the entity half
                    // (ADR-0678): every whole-tree walk — traversal
                    // bounds, variable collection, notifications — sees
                    // both, never the entity side alone.
                    if let Some(post_where) = &search.post_where {
                        walk_expr(post_where, ExprRole::Read, visitor)?;
                    }
                    walk_search_spec(&search.spec, visitor)?;
                }
            }
            // A write target's own payload names what the statement brings
            // into existence, so it is a write target, not read evidence.
            Clause::Create { patterns } => {
                for pattern in patterns {
                    walk_pattern(pattern, ExprRole::WriteTarget, visitor)?;
                }
            }
            Clause::Merge {
                pattern,
                on_create,
                on_match,
            } => {
                walk_pattern(pattern, ExprRole::WriteTarget, visitor)?;
                for item in on_create.iter().chain(on_match) {
                    walk_set_item(item, visitor)?;
                }
            }
            Clause::Call {
                args, where_clause, ..
            } => {
                for arg in args.args() {
                    walk_expr(arg, ExprRole::Read, visitor)?;
                }
                if let Some(where_clause) = where_clause {
                    walk_expr(where_clause, ExprRole::Read, visitor)?;
                }
            }
            Clause::Delete { expressions, .. } => {
                for expr in expressions {
                    walk_expr(expr, ExprRole::Read, visitor)?;
                }
            }
            Clause::Set { items } => {
                for item in items {
                    walk_set_item(item, visitor)?;
                }
            }
            Clause::Remove { items } => {
                for item in items {
                    walk_remove_item(item, visitor)?;
                }
            }
            Clause::With {
                items,
                order,
                skip,
                limit,
                where_clause,
                group_by,
                ..
            } => {
                // The projection and its tail are the caller's position
                // policy under the non-descending walk.
                if visitor.enters_projections_and_bodies() {
                    walk_projection(items, order, skip, limit, group_by, visitor)?;
                    if let Some(where_clause) = where_clause {
                        walk_expr(where_clause, ExprRole::Read, visitor)?;
                    }
                }
            }
            Clause::Return {
                items,
                order,
                skip,
                limit,
                group_by,
                ..
            } => {
                if visitor.enters_projections_and_bodies() {
                    walk_projection(items, order, skip, limit, group_by, visitor)?;
                }
            }
            Clause::Unwind { expression, .. } => walk_expr(expression, ExprRole::Read, visitor)?,
            Clause::LoadCsv { url, .. } => walk_expr(url, ExprRole::Read, visitor)?,
            Clause::CallSubquery {
                query,
                in_transactions,
                ..
            } => {
                if visitor.enters_projections_and_bodies() {
                    walk_query_at(query, true, visitor)?;
                }
                if let Some(tx) = in_transactions {
                    // The one slot enumeration lives in
                    // `InTransactions::exprs`, so the walker cannot drift
                    // from the planner's modifier checks.
                    for expr in tx.exprs() {
                        walk_expr(expr, ExprRole::Read, visitor)?;
                    }
                }
            }
            Clause::Conditional {
                branches,
                else_query,
            } => {
                for (predicate, query) in conditional_arm_bodies(branches, else_query.as_deref()) {
                    if let Some(predicate) = predicate {
                        walk_expr(predicate, ExprRole::Read, visitor)?;
                    }
                    if visitor.enters_projections_and_bodies() {
                        walk_query_at(query, true, visitor)?;
                    }
                }
            }
            Clause::Foreach { list, clauses, .. } => {
                walk_expr(list, ExprRole::Read, visitor)?;
                if visitor.enters_projections_and_bodies() {
                    walk_clauses_at(clauses, true, visitor)?;
                }
            }
            Clause::Use { graph } => walk_expr(graph, ExprRole::Read, visitor)?,
            Clause::Catalog(_)
            | Clause::CreateIndex { .. }
            | Clause::DropIndex { .. }
            | Clause::ShowIndexes
            | Clause::Finish => {}
        }
    }
    ControlFlow::Continue(())
}

/// Walk every expression of a `<source specification clause>`.
/// The slot enumeration and its exhaustive-match compile guarantee live
/// in `SearchSpec::exprs` (ADR-0379); the planner consumes the same
/// exactly `SearchSpec::exprs()`'s consumer, so there is no second
/// match here to drift.
fn walk_search_spec<'a, V: ClauseVisitor<'a>>(
    spec: &'a SearchSpec,
    visitor: &mut V,
) -> ControlFlow<()> {
    for expr in spec.exprs() {
        walk_expr(expr, ExprRole::Read, visitor)?;
    }
    ControlFlow::Continue(())
}

/// Pre-order expression walk used by [`walk_query`]: unlike
/// [`Expr::visit`], descends into the pattern- and subquery-bearing
/// variants that [`Expr::children`] deliberately skips. The enclosing
/// [`ExprRole`] is handed to the callback and inherited by every child.
/// The callback answers with [`ControlFlow`]: a [`Break`](ControlFlow::Break)
/// stops the whole descent — this walk and every clause walk above it —
/// at the first expression that answers, the early-exit seam
/// [`Expr::any_deep`](crate::Expr::any_deep) rides.
pub(crate) fn walk_expr<'a, V: ClauseVisitor<'a>>(
    expr: &'a Expr,
    role: ExprRole,
    visitor: &mut V,
) -> ControlFlow<()> {
    visitor.on_expr(expr, role)?;
    // An expression-subquery body is walked as a nested query instead of
    // the generic child descent — the one accessor decides which
    // expressions open one (a new variant extends it, not every walk) —
    // and only for a visitor that descends past a clause's own reads;
    // the non-descending sink's own `expr_vars` already carries the
    // body's mentions (its documented over-approximation).
    match expr.bearing() {
        Some(Bearing::Subquery(query)) if visitor.enters_projections_and_bodies() => {
            walk_query_at(query, true, visitor)
        }
        Some(Bearing::Subquery(_)) => ControlFlow::Continue(()),
        Some(Bearing::Pattern(path)) => walk_pattern(path, role, visitor),
        None => {
            // Every scope-bearing variant is matched above (the
            // classification and the match read the same `bearing`
            // answer), so what remains is the flat child walk, folded
            // through the one early-exit policy.
            until_break(
                |visit| expr.each_child(&mut |child| visit(child)),
                |child| walk_expr(child, role, visitor),
            )
        }
    }
}

/// [`Expr::any_deep`](crate::Expr::any_deep)'s descent, spelled beside
/// the other visitor adapters: `pred` over `expr` and every descendant
/// the one deep pre-order walk ([`walk_expr`]) reaches, short-circuit at
/// the first expression that answers — the probe's home module
/// (`walk`) keeps only the delegation.
pub(crate) fn expr_any_deep(expr: &Expr, pred: &mut impl FnMut(&Expr) -> bool) -> bool {
    struct PredSink<'v, P>
    where
        P: FnMut(&Expr) -> bool,
    {
        pred: &'v mut P,
    }

    impl<'v, 'a, P> ClauseVisitor<'a> for PredSink<'v, P>
    where
        P: FnMut(&Expr) -> bool,
    {
        fn on_expr(&mut self, expr: &'a Expr, _role: ExprRole) -> ControlFlow<()> {
            if (self.pred)(expr) {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        }
    }

    walk_expr(expr, ExprRole::Read, &mut PredSink { pred }).is_break()
}

/// The shared projection shape of `WITH` and `RETURN`; every position is a
/// read.
fn walk_projection<'a, V: ClauseVisitor<'a>>(
    items: &'a [Projection],
    order: &'a [OrderItem],
    skip: &'a Option<Expr>,
    limit: &'a Option<Expr>,
    group_by: &'a Option<Vec<Expr>>,
    visitor: &mut V,
) -> ControlFlow<()> {
    for item in items {
        walk_expr(&item.expr, ExprRole::Read, visitor)?;
    }
    for item in order {
        walk_expr(&item.expr, ExprRole::Read, visitor)?;
    }
    for expr in skip.iter().chain(limit) {
        walk_expr(expr, ExprRole::Read, visitor)?;
    }
    if let Some(group_by) = group_by {
        for expr in group_by {
            walk_expr(expr, ExprRole::Read, visitor)?;
        }
    }
    ControlFlow::Continue(())
}

/// A `SET` item: the target is a write target, the value a read (so
/// `SET n.key = n.other` still reads `other` — ADR-0363 decision 13).
fn walk_set_item<'a, V: ClauseVisitor<'a>>(item: &'a SetItem, visitor: &mut V) -> ControlFlow<()> {
    match item {
        SetItem::Property { target, value }
        | SetItem::ReplaceAll { target, value }
        | SetItem::MergeMap { target, value }
        | SetItem::LabelsFunction { target, value, .. } => {
            walk_expr(target, ExprRole::WriteTarget, visitor)?;
            walk_expr(value, ExprRole::Read, visitor)
        }
        SetItem::Labels { target, labels } => {
            walk_expr(target, ExprRole::WriteTarget, visitor)?;
            for label in labels {
                walk_label_expr(label, ExprRole::WriteTarget, visitor)?;
            }
            ControlFlow::Continue(())
        }
    }
}

/// A `REMOVE` item: every position is a write target.
fn walk_remove_item<'a, V: ClauseVisitor<'a>>(
    item: &'a RemoveItem,
    visitor: &mut V,
) -> ControlFlow<()> {
    match item {
        RemoveItem::Property { target } => walk_expr(target, ExprRole::WriteTarget, visitor),
        RemoveItem::Labels { target, labels } => {
            walk_expr(target, ExprRole::WriteTarget, visitor)?;
            for label in labels {
                walk_label_expr(label, ExprRole::WriteTarget, visitor)?;
            }
            ControlFlow::Continue(())
        }
    }
}

/// Every expression a path pattern carries — each payload field's, then
/// the pattern's own `WHERE` — each level folded through the one
/// early-exit policy. The pattern's *binding* positions are not walked
/// here: the canonical anchor list ([`pattern_anchor_variables`]) owns
/// them, so this walk streams expressions only and a reader needing
/// "every name a pattern mentions" reads that list beside this walk
/// ([`crate::path_pattern_mentions`], the name-collection module's
/// collector built on both).
pub(crate) fn walk_pattern<'a, V: ClauseVisitor<'a>>(
    pattern: &'a PathPattern,
    role: ExprRole,
    visitor: &mut V,
) -> ControlFlow<()> {
    until_break(
        |visit| walk_pattern_payloads(pattern, &mut |payload| visit(payload)),
        |payload| {
            until_break(
                |visit| for_each_payload_field(payload, &mut |expr| visit(expr)),
                |expr| walk_expr(expr, role, visitor),
            )
        },
    )?;
    if let Some(where_clause) = pattern.where_clause.as_deref() {
        return walk_expr(where_clause, role, visitor);
    }
    ControlFlow::Continue(())
}

/// The expressions inside a label expression's dynamic (`$(…)`) forms.
fn walk_label_expr<'a, V: ClauseVisitor<'a>>(
    label_expr: &'a LabelExpr,
    role: ExprRole,
    visitor: &mut V,
) -> ControlFlow<()> {
    until_break(
        |visit| each_label_expr_child(label_expr, &mut |child| visit(child)),
        |child| walk_expr(child, role, visitor),
    )
}

#[cfg(test)]
mod tests;
