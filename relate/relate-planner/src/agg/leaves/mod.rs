//! Scoped expression-leaf collection shared by projection grouping checks
//! ([`super::check_item_grouping`]), post-projection subclause checks
//! ([`super::subclause`]), and expression-embedded subquery bodies
//! ([`subquery`]).
//!
//! Keeps leaf classification, pattern-anchor correlation, and the stateful
//! [`LeafWalk`] walker in one self-contained subsystem below `agg` so
//! `agg/mod.rs` and `agg/subclause.rs` depend one-way on it.

use relate_core::Result;
use relate_ir::{
    is_agg_call, is_agg_expr, try_for_each_scope_child, Bearing, ChildScope, Expr,
    MapProjectionItem, PathPattern, Query, SubqueryOrigin,
};
use relate_names::SmallName;

use crate::binding::Env;

mod subquery;

use subquery::collect_subquery_body_leaves;

/// How an expression-embedded subquery body scopes references relative to
/// the outer aggregating projection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SubqueryScopeMode {
    /// Implicit grouping (no `GROUP BY`): subquery bodies import enclosing
    /// variables (including pattern anchors like `EXISTS { (s)-[:R]->(o) }`),
    /// never inset property grouping keys (`a.p` reads `a`).
    Implicit,
    /// Explicit `GROUP BY`: non-grouping outer variables are not in
    /// post-grouping scope, so pattern anchors introduced by a
    /// user-written subquery body's graph clauses bind fresh locally,
    /// while a pattern comprehension inside an aggregating item keeps
    /// its join semantics
    /// ([`PatternAnchorSite::ComprehensionClause`]) and inset property
    /// expressions (`a.p`) stay whole so they can match explicit
    /// property grouping keys.
    Explicit,
}

/// Policy parameterizing [`LeafWalk`] across enclosing projection items,
/// nested element-scoping constructs, post-projection subclauses, and
/// nested subquery-expression bodies.
#[derive(Clone, Copy)]
pub(super) enum LeafWalkPolicy {
    /// Top-level enclosing projection item, carrying whether the item
    /// aggregates (`item_aggregates`): aggregate calls fold the group
    /// (pruned), atomic and compound property leaves stay whole, and
    /// subquery-expression bodies merge their outer reads under
    /// `SubqueryScopeMode`. A pattern comprehension's joined anchors are
    /// an enclosing-row read only when the item aggregates — a
    /// non-aggregating item's comprehension evaluates per group with its
    /// anchors unbound.
    ProjectionItem {
        mode: SubqueryScopeMode,
        item_aggregates: bool,
    },
    /// Inside an element-scoping construct (comprehension, quantifier,
    /// `reduce`, pattern predicate) of an enclosing projection item:
    /// aggregate calls stay pruned and subqueries keep
    /// `SubqueryScopeMode` and the item's aggregating-ness, but compound
    /// properties (`a.p.q`, `{a: x}.a`) descend so locally bound element
    /// variables are subtracted instead of misreported as outer
    /// non-grouping leaves.
    NestedElement {
        mode: SubqueryScopeMode,
        item_aggregates: bool,
    },
    /// Post-projection subclause (`ORDER BY` / `WITH … WHERE`): aggregate
    /// calls are pruned, compound properties descend into their constituent
    /// leaves (so `ORDER BY n.a.b` or `ORDER BY properties(n).name` under
    /// `GROUP BY n` checks `n` / `n.a`), and subquery bodies stay
    /// uncollected (their own scopes validate independently).
    PostProjectionSubclause,
    /// Inside an `EXISTS`/`COUNT`/`COLLECT` subquery body: aggregate calls
    /// are local to the subquery (so their arguments are walked), compound
    /// properties descend so locally bound variables are subtracted, only
    /// names bound in `outer_names` count as enclosing-row reads, and
    /// unbound direct leaves stay whole (`Explicit`) or project to their
    /// base variable (`Implicit`).
    SubqueryBody(SubqueryScopeMode),
}

/// Whether a pattern belongs to an expression predicate (`(a)-[:R]->(b)`),
/// a user-written subquery graph clause (`MATCH`/`CREATE`/`MERGE`), or a
/// pattern comprehension's synthesized graph clause (ADR-0685).
#[derive(Clone, Copy)]
enum PatternAnchorSite {
    /// Expression pattern predicate: any anchor present in `outer_names`
    /// correlates with the enclosing row regardless of grouping mode.
    Predicate,
    /// A user-written subquery body's graph clause
    /// (`MATCH`/`CREATE`/`MERGE`), carrying the body walk's grouping
    /// mode: correlates with `outer_names` under implicit grouping,
    /// binds fresh locally under explicit `GROUP BY`.
    GraphClause(SubqueryScopeMode),
    /// A pattern comprehension's synthesized body's graph clause
    /// (ADR-0685), reached from an **aggregating** projection item: every
    /// outer name the pattern mentions joins the enclosing row, under
    /// both grouping modes — inside an aggregating item the comprehension
    /// reads the row through that join, and only a recognizable grouping
    /// key (a variable, a property access, a static map access on a
    /// variable) covers it. A non-aggregating item's comprehension never
    /// reaches this site: it evaluates per group with its anchors
    /// unbound, so they read nothing of the row.
    ComprehensionClause,
}

impl PatternAnchorSite {
    /// Whether an unbound anchor at this site correlates with an
    /// enclosing-row variable (`true`, a read of that row) rather than
    /// binding fresh locally — the one statement of the anchor-import
    /// rule: a pattern predicate and a pattern comprehension's
    /// synthesized graph clause join under every mode, a user-written
    /// subquery body's graph clause joins under implicit grouping and
    /// binds fresh under explicit `GROUP BY` (non-grouping outer
    /// variables are not in post-grouping scope).
    fn correlates(self, name: &SmallName, outer_names: &Env) -> bool {
        let joins = match self {
            Self::Predicate | Self::ComprehensionClause => true,
            Self::GraphClause(SubqueryScopeMode::Implicit) => true,
            Self::GraphClause(SubqueryScopeMode::Explicit) => false,
        };
        joins && is_outer_name(name, outer_names)
    }
}

/// The body a subquery walk enters, deciding its graph clauses' anchor
/// site once the body's grouping mode is known.
#[derive(Clone, Copy)]
enum BodySource {
    /// A user-written `EXISTS`/`COUNT`/`COLLECT { … }` expression body
    /// or a `CALL { … }` / `WHEN` arm.
    UserWritten,
    /// A pattern comprehension's synthesized body (ADR-0685).
    Synthesized,
}

impl LeafWalkPolicy {
    /// Whether the walk is in an enclosing expression (projection item,
    /// nested element inside one, or post-projection subclause) rather than
    /// inside a subquery body.
    fn is_enclosing(self) -> bool {
        match self {
            Self::ProjectionItem { .. }
            | Self::NestedElement { .. }
            | Self::PostProjectionSubclause => true,
            Self::SubqueryBody(_) => false,
        }
    }

    /// Whether a [`LeafShape::CompoundProperty`] (`a.p.q`, `{a: n}.a`,
    /// `properties(n).name`) is emitted whole as a rejected compound leaf
    /// rather than descending into its target expression. Only top-level
    /// projection items keep compound properties whole.
    fn keeps_compound_leaves(self) -> bool {
        match self {
            Self::ProjectionItem { .. } => true,
            Self::NestedElement { .. } | Self::PostProjectionSubclause | Self::SubqueryBody(_) => {
                false
            }
        }
    }

    /// Policy when entering an element-scoping construct (`ChildScope::Element`
    /// or `Bearing::Pattern`): downgrades `ProjectionItem` to `NestedElement`
    /// so compound properties descend and subtract local element binders.
    fn in_nested_element(self) -> Self {
        match self {
            Self::ProjectionItem {
                mode,
                item_aggregates,
            }
            | Self::NestedElement {
                mode,
                item_aggregates,
            } => Self::NestedElement {
                mode,
                item_aggregates,
            },
            Self::PostProjectionSubclause => Self::PostProjectionSubclause,
            Self::SubqueryBody(mode) => Self::SubqueryBody(mode),
        }
    }

    /// Subquery-body scope mode when descending into `EXISTS`/`COUNT`/`COLLECT`,
    /// or `None` for post-projection subclauses.
    fn subquery_mode(self) -> Option<SubqueryScopeMode> {
        match self {
            Self::ProjectionItem { mode, .. }
            | Self::NestedElement { mode, .. }
            | Self::SubqueryBody(mode) => Some(mode),
            Self::PostProjectionSubclause => None,
        }
    }

    /// Whether an unbound direct leaf rooted at `base` is an enclosing-row
    /// read. Inside a subquery body, a name absent from `outer_names` is an
    /// undefined variable (for the binder to reject as `UndefinedVariable`),
    /// not a non-grouping reference to an enclosing-row variable.
    fn admits_leaf(self, base: &SmallName, outer_names: &Env) -> bool {
        match self {
            Self::ProjectionItem { .. }
            | Self::NestedElement { .. }
            | Self::PostProjectionSubclause => true,
            Self::SubqueryBody(_) => is_outer_name(base, outer_names),
        }
    }

    /// Shape of an admitted direct leaf under this policy.
    fn emit_leaf(self, expr: &Expr, base: &SmallName) -> Expr {
        match self {
            Self::ProjectionItem { .. }
            | Self::NestedElement { .. }
            | Self::PostProjectionSubclause
            | Self::SubqueryBody(SubqueryScopeMode::Explicit) => expr.clone(),
            Self::SubqueryBody(SubqueryScopeMode::Implicit) => Expr::Variable(base.clone()),
        }
    }
}

/// Whether `name` is bound in the enclosing row scope (`outer_names`).
pub(super) fn is_outer_name(name: &SmallName, outer_names: &Env) -> bool {
    name.with_str(|text| outer_names.contains_key(text))
}

/// The single-source classification of an atomic row leaf shared by
/// [`leaf_root_name`] and [`LeafWalk::walk_expr`].
enum LeafShape<'a> {
    /// Bare variable (`a`).
    Variable(&'a SmallName),
    /// Single-hop property on a bare variable (`a.p` or constant-key `a[$k]`).
    DirectProperty(&'a SmallName),
    /// Static property on a compound row-reading target (`a.p.q`, `{a: n}.a`,
    /// `f(a).p`, `x[k].p`) that carries no aggregation.
    CompoundProperty,
}

/// Classify `expr` as an atomic row leaf, or `None` if it is not one.
///
/// An atomic row leaf is:
/// - a bare variable (`a`),
/// - a single-hop static property on a bare variable (`a.p`),
/// - a static property on a compound target that carries no aggregation and
///   mentions a row variable (`relate_ir::mentions_any_variable`: any variable
///   mention, never literals, containers `{a: 1 + 2}.a`, client parameters
///   `$p.x` / `date($d).year`, folded values, or volatile calls `rand().x`,
///   which read nothing from the group's rows), or
/// - a dynamic property whose target is a bare variable AND whose key is a
///   per-row constant (`is_seek_const`'s literal-and-parameter set). A
///   dynamic property of a chained/computed target (`a.meta[$k]`, `f(a)[$k]`)
///   or with a row-expression key (`a[k]`) is NOT an atomic leaf so the walk
///   descends into both target and key.
fn classify_leaf(expr: &Expr) -> Option<LeafShape<'_>> {
    match expr {
        Expr::Variable(v) => Some(LeafShape::Variable(v)),
        Expr::DynamicProperty { expr: target, key } if key.is_seek_const() => match target.as_ref()
        {
            Expr::Variable(v) => Some(LeafShape::DirectProperty(v)),
            _ => None,
        },
        Expr::Property { expr: target, .. } => match target.as_ref() {
            Expr::Variable(v) => Some(LeafShape::DirectProperty(v)),
            _ if !is_agg_expr(target) && relate_ir::mentions_any_variable(target) => {
                Some(LeafShape::CompoundProperty)
            }
            _ => None,
        },
        _ => None,
    }
}

/// The single-hop variable name a leaf reads from (a bare variable, or a
/// direct property's base variable). Intentionally returns `None` for
/// compound targets (`a.p.q`, `{a: n}.a`) so `leaf_allowed_as_group` never
/// admits them as simple grouping leaves and `non_grouping_ref` keeps the
/// nameless message for compound targets.
pub(super) fn leaf_root_name(leaf: &Expr) -> Option<&SmallName> {
    match classify_leaf(leaf) {
        Some(LeafShape::Variable(v) | LeafShape::DirectProperty(v)) => Some(v),
        Some(LeafShape::CompoundProperty) | None => None,
    }
}

/// Collect every variable or property leaf `expr` reads outside its
/// aggregate calls, with nested scope binders subtracted under `policy`.
pub(super) fn collect_scoped_leaves(
    expr: &Expr,
    outer_names: &Env,
    policy: LeafWalkPolicy,
) -> Result<Vec<Expr>> {
    let mut out = Vec::new();
    LeafWalk::new(Vec::new(), outer_names, policy, &mut out).walk_expr(expr)?;
    Ok(out)
}

/// Lexical level tag carried by each pushed frame on [`ScopeStack`] so every
/// push and pop names the scope level it opens or closes and catches
/// unbalanced transitions loudly. The bottom frame holds `level: None`, so it
/// is unrepresentable as a `push_frame` or `pop_frame` target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScopeLevel {
    Stage,
    PartValue,
    PartClauses,
    Foreach,
    Element,
}

struct ScopeFrame {
    level: Option<ScopeLevel>,
    names: Vec<String>,
}

/// Lexical frame stack of locally bound variable names shared by [`LeafWalk`]
/// and [`subquery::SubqueryLeafWalker`]. `frames[0]` holds the initial `bound`
/// scope (`level: None`), and each pushed frame is one tagged [`ScopeLevel`],
/// so scope transitions push and pop frames by level instead of maintaining
/// index watermarks into one flat vector.
///
/// Two scope readings are distinct by name:
/// - [`Self::contains`] / [`Self::visible_names`]: the union across all active
///   frames (every locally bound name currently in scope).
/// - [`Self::local_frame_mut`] / [`Self::bind`] / [`Self::replace_local_frame`]:
///   the innermost frame where new bindings land and where `WITH`/`RETURN`
///   projections replace clause-local bindings.
struct ScopeStack {
    frames: Vec<ScopeFrame>,
}

impl ScopeStack {
    fn new(bound: Vec<String>) -> Self {
        let mut stack = Self {
            frames: vec![ScopeFrame {
                level: None,
                names: Vec::new(),
            }],
        };
        stack.bind_all(bound);
        stack
    }

    fn contains(&self, name: &str) -> bool {
        self.frames
            .iter()
            .any(|frame| frame.names.iter().any(|bound| bound == name))
    }

    fn visible_names(&self) -> Vec<String> {
        let mut out = Vec::new();
        for frame in &self.frames {
            for name in &frame.names {
                relate_ir::push_unique(&mut out, name.clone());
            }
        }
        out
    }

    fn local_frame_mut(&mut self) -> &mut Vec<String> {
        &mut self
            .frames
            .last_mut()
            .expect("ScopeStack always retains its bottom frame")
            .names
    }

    fn bind(&mut self, name: String) {
        relate_ir::push_unique(self.local_frame_mut(), name);
    }

    fn bind_all(&mut self, names: impl IntoIterator<Item = String>) {
        for name in names {
            self.bind(name);
        }
    }

    fn push_frame(&mut self, level: ScopeLevel, names: impl IntoIterator<Item = String>) {
        self.frames.push(ScopeFrame {
            level: Some(level),
            names: Vec::new(),
        });
        self.bind_all(names);
    }

    fn pop_frame(&mut self, expected: ScopeLevel) {
        let top_level = self.frames.last().and_then(|frame| frame.level);
        assert_eq!(
            top_level,
            Some(expected),
            "unbalanced scope pop: top is {top_level:?}, expected Some({expected:?})"
        );
        self.frames.pop();
    }

    fn replace_local_frame(&mut self, names: impl IntoIterator<Item = String>) {
        self.local_frame_mut().clear();
        self.bind_all(names);
    }
}

/// Stateful pre-order scoped expression-leaf walker shared by
/// [`collect_scoped_leaves`] and [`subquery::SubqueryLeafWalker`].
struct LeafWalk<'a> {
    scopes: ScopeStack,
    outer_names: &'a Env,
    policy: LeafWalkPolicy,
    out: &'a mut Vec<Expr>,
}

impl<'a> LeafWalk<'a> {
    fn new(
        bound: Vec<String>,
        outer_names: &'a Env,
        policy: LeafWalkPolicy,
        out: &'a mut Vec<Expr>,
    ) -> Self {
        Self {
            scopes: ScopeStack::new(bound),
            outer_names,
            policy,
            out,
        }
    }

    fn is_bound(&self, name: &SmallName) -> bool {
        name.with_str(|text| self.scopes.contains(text))
    }

    /// Run `f` with a temporary [`ScopeLevel::Element`] frame holding `names`,
    /// popping it on both `Ok` and `Err`.
    fn with_bindings(
        &mut self,
        names: impl IntoIterator<Item = String>,
        f: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<()> {
        self.scopes.push_frame(ScopeLevel::Element, names);
        let result = f(self);
        self.scopes.pop_frame(ScopeLevel::Element);
        result
    }

    /// Run `f` inside a nested element scope: pushes a temporary frame for
    /// `names` and transitions `ProjectionItem` to `NestedElement` so compound
    /// properties descend and subtract local binders.
    fn with_nested_element(
        &mut self,
        names: impl IntoIterator<Item = String>,
        f: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<()> {
        let saved_policy = self.policy;
        self.policy = saved_policy.in_nested_element();
        let result = self.with_bindings(names, f);
        self.policy = saved_policy;
        result
    }

    /// Classify a pattern's anchor variables against `self.scopes` under
    /// `self.policy` and `site`: already-bound names are skipped; anchors
    /// that [`PatternAnchorSite::correlates`] admits are emitted as
    /// enclosing-row reads; all other anchors bind fresh into the local
    /// frame.
    fn classify_pattern_anchors(&mut self, path: &PathPattern, site: PatternAnchorSite) {
        for name in relate_ir::pattern_anchor_variables(path) {
            if self.is_bound(&name) {
                continue;
            }
            if site.correlates(&name, self.outer_names) {
                self.out.push(Expr::Variable(name));
            } else {
                self.scopes.bind(name.to_string());
            }
        }
    }

    /// Walk `expr` in pre-order under `self.policy`, collecting unbound
    /// enclosing-row leaves into `self.out`.
    fn walk_expr(&mut self, expr: &Expr) -> Result<()> {
        if self.policy.is_enclosing() && is_agg_call(expr) {
            return Ok(());
        }

        match classify_leaf(expr) {
            Some(LeafShape::Variable(base) | LeafShape::DirectProperty(base)) => {
                if !self.is_bound(base) && self.policy.admits_leaf(base, self.outer_names) {
                    self.out.push(self.policy.emit_leaf(expr, base));
                }
                return Ok(());
            }
            Some(LeafShape::CompoundProperty) if self.policy.keeps_compound_leaves() => {
                self.out.push(expr.clone());
                return Ok(());
            }
            Some(LeafShape::CompoundProperty) | None => {}
        }

        // The subquery arm reads the payload accessor that carries the
        // origin beside the body — the public `Bearing` shape keeps only
        // the derived shadow binding (semver).
        if let Some((query, origin)) = expr.subquery_payload() {
            let source = match origin {
                SubqueryOrigin::Subquery => BodySource::UserWritten,
                SubqueryOrigin::Comprehension { .. } => BodySource::Synthesized,
            };
            let shadow = origin.path_shadow();
            return self.with_bindings(shadow.map(ToString::to_string), |walk| {
                walk.walk_subquery_body(query, source)
            });
        }
        if let Some(Bearing::Pattern(path)) = expr.bearing() {
            return self.walk_pattern_predicate(path);
        }

        if let Expr::MapProjection {
            expr: target,
            items,
        } = expr
        {
            self.walk_map_projection(target, items)?;
        }

        // Per-element bodies scope the identifiers their variant binds, so the
        // shared fallible walk pushes them for the body's descent and stops
        // immediately on the first error.
        try_for_each_scope_child(expr, &mut |child, scope| match scope {
            ChildScope::Enclosing => self.walk_expr(child),
            ChildScope::Element(names) => self
                .with_nested_element(names.into_iter().map(|name| name.to_string()), |walk| {
                    walk.walk_expr(child)
                }),
        })
    }

    /// Walk a nested query body (`EXISTS`/`COUNT`/`COLLECT`, `CALL { … }`,
    /// or `WHEN`/`ELSE` arm) under this walk's visible bound names and
    /// `policy.subquery_mode()`, resolving the body's graph-clause anchor
    /// site from `source` and that mode — the one place both facts are
    /// known. No-op when the policy does not descend into subquery bodies
    /// (`PostProjectionSubclause`).
    fn walk_subquery_body(&mut self, query: &Query, source: BodySource) -> Result<()> {
        let Some(mode) = self.policy.subquery_mode() else {
            return Ok(());
        };
        let anchor_site = match source {
            BodySource::UserWritten => PatternAnchorSite::GraphClause(mode),
            // A pattern comprehension inside an aggregating item joins
            // its outer anchors — the read must be covered by a
            // recognizable grouping key (REL8-4015). Inside a
            // non-aggregating item (or another body) it evaluates per
            // group with its anchors unbound, so they read nothing of
            // the row.
            BodySource::Synthesized => match self.policy {
                LeafWalkPolicy::ProjectionItem {
                    item_aggregates: true,
                    ..
                }
                | LeafWalkPolicy::NestedElement {
                    item_aggregates: true,
                    ..
                } => PatternAnchorSite::ComprehensionClause,
                _ => PatternAnchorSite::GraphClause(mode),
            },
        };
        collect_subquery_body_leaves(
            query,
            self.scopes.visible_names(),
            self.outer_names,
            mode,
            anchor_site,
            self.out,
        )
    }

    /// A pattern predicate correlates already-bound outer names and binds
    /// fresh element variables locally for its own payload/WHERE checks.
    fn walk_pattern_predicate(&mut self, path: &PathPattern) -> Result<()> {
        self.with_nested_element(std::iter::empty(), |walk| {
            walk.classify_pattern_anchors(path, PatternAnchorSite::Predicate);
            relate_ir::try_for_each_pattern_expr(path, &mut |child| walk.walk_expr(child))
        })
    }

    fn walk_map_projection(&mut self, target: &Expr, items: &[MapProjectionItem]) -> Result<()> {
        for item in items {
            match item {
                MapProjectionItem::Variable { name } => {
                    self.walk_expr(&Expr::Variable(name.clone()))?;
                }
                MapProjectionItem::Property { key } => {
                    let prop = Expr::property(target.clone(), key.clone());
                    self.walk_expr(&prop)?;
                }
                MapProjectionItem::KeyValue { .. } | MapProjectionItem::AllProperties => {}
            }
        }
        Ok(())
    }
}
