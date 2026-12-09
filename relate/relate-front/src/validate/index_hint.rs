//! `USING INDEX` hint fulfillability: 42N62 for an undefined hint variable,
//! 42N76 for a hint the MATCH cannot serve.
//!
//! A hint `USING INDEX <var>:<Label>(<prop>)` is fulfillable exactly when
//! the MATCH's graph pattern binds `<var>` as a *node* carrying `<Label>`
//! (in the pattern — a label disjunction counts through its arms:
//! `(n:Movie|Genre)` fulfils a hint on `:Movie`, live Neo4j 2026.11 — or
//! in a label predicate, which must *assert* the label: a disjunctive
//! label predicate asserts no single label, live 2026.09) or as a
//! *relationship* of type `<Label>` (in the pattern's type expression),
//! and the WHERE clause
//! contains a compatible predicate on `<var>.<prop>` for every hinted
//! property (a composite hint `(a, b)` needs both keys, each from the
//! inline map, an element `WHERE` or the clause `WHERE`) — an
//! equality/range comparison, an `IN`, a string predicate, `IS NOT NULL`
//! (served from a RANGE index, so not under a `TEXT INDEX` or `POINT INDEX`
//! hint), a `point.withinBBox(<var>.<prop>, …)` bounding box, or a bounded
//! `point.distance(<var>.<prop>, …) < d` / `<= d` radius check (the point
//! seeks, plain `USING INDEX` and `USING POINT INDEX` hints only). The
//! predicate must sit in the WHERE
//! clause's top-level boolean structure — reachable through `AND`, `OR`,
//! `NOT` and parentheses only; under `XOR` or any other expression it does
//! not count (live Neo4j 2026.11). `id(v)`/`elementId(v)` as the
//! compared value is not a constant an index can serve, and `IS NULL`,
//! `NOT v.p IS NULL` and `<>` are not index predicates either (all
//! live-verified, 2026.10.1). Every rule here is live-verified against
//! neo4j:2026.09-enterprise; Relate's planner is not cost-based, so the
//! hint steers nothing — only the compile-time rejection is reproduced.
//!
//! The typed spellings — `USING RANGE INDEX <var>:<Label>(<prop>)`
//! (`relate_parser::IndexHintKind::RangeIndex`), `USING TEXT INDEX
//! <var>:<Label>(<prop>)` (`relate_parser::IndexHintKind::TextIndex`), and
//! `USING POINT INDEX <var>:<Label>(<prop>)`
//! (`relate_parser::IndexHintKind::PointIndex`) —
//! pass through this same battery: RANGE was verified against Neo4j
//! 2026.10.1 accepted-with-an-equality-predicate and TEXT with a CONTAINS
//! predicate. The kind-specific rules sit in `capabilities`: `IS NOT NULL`
//! (plain and RANGE hints are served by it, TEXT and POINT hints are not),
//! spatial seeks (plain and POINT hints only), and the compared value (a
//! TEXT hint is not served by a comparison or `IN` whose value is known not
//! to be a string, such as `n.age = 30` or `n.name IN ['a', null]` — live
//! Neo4j 2026.11).
//! Otherwise the kinds differ only in the spelling the 42N76 text renders.
//!
//! Label and property identity is exact (labels are case-sensitive
//! everywhere else in the engine; only function names are matched
//! case-insensitively).

use crate::ast::boolean_slot::is_boolean_operator;
use crate::ast::tree::{call_named, expr_contains, var_property, SubqueryDescent};
use crate::ident_hash::{IdentHashMap, IdentHashSet};
use relate_model::identifier::quote_identifier_shaped;
use relate_model::EntityKind;
use relate_names::SmallName;

use relate_core::LiteralValueKind;
use relate_error::{EngineError, ErrorKind};
use relate_parser::{
    Clause, ComparisonExpr, Expr, ExprKind, IndexHint, IndexHintKind, LabelExpr, MatchClause,
    PatternElement, PatternPath,
};

use super::static_literal::{outside, static_list_element_kinds, static_type_outside};

/// The hint battery, one pass per `MATCH` clause.
pub fn validate_index_hints(clauses: &[Clause]) -> Result<(), EngineError> {
    for clause in clauses {
        if let Clause::Match(mc) = clause {
            reject_unfulfillable_index_hints(mc)?;
        }
    }
    Ok(())
}

fn reject_unfulfillable_index_hints(mc: &MatchClause) -> Result<(), EngineError> {
    if mc.using_index.is_empty() {
        return Ok(());
    }
    let pattern = PatternBindings::of(&mc.pattern);
    let clause_where = mc.where_expr.as_ref();
    for hint in &mc.using_index {
        let Some(var) = pattern.vars.get(&hint.variable) else {
            return Err(hint.variable.with_str(EngineError::undefined_variable));
        };
        // A node hint needs its label servable from the pattern (asserted,
        // or an arm of a label disjunction) or asserted by an in-scope WHERE
        // label predicate; a relationship hint (`USING INDEX r:REL(p)`) needs
        // the type in the relationship pattern's type expression.
        if !(var.serves_label(hint, clause_where) && var.serves_predicate(hint, clause_where)) {
            return Err(unfulfillable_hint(hint));
        }
    }
    Ok(())
}

fn unfulfillable_hint(hint: &IndexHint) -> EngineError {
    EngineError::semantic(
        ErrorKind::InvalidPatternCharacter,
        format!(
            "unfulfillable hints: the hint(s) USING {} {}:{}({}) cannot be fulfilled",
            hint.kind.as_written(),
            // Both names render through the canonical display quoting
            // (bare when plain, backtick-escaped otherwise — the same
            // policy `properties_text` applies), so an exotic name
            // cannot break the message carrying it.
            hint.variable.with_str(quote_identifier_shaped),
            hint.label.with_str(quote_identifier_shaped),
            hint.properties_text()
        ),
    )
}

/// What the graph pattern asserts about one variable name.
struct VarBinding<'a> {
    kind: EntityKind,
    /// The labels a node hint can be served through (asserted, or a
    /// disjunction arm) or the types a relationship pattern asserts.
    asserted: IdentHashSet<SmallName>,
    /// The predicates the pattern element carries itself: its inline
    /// property map (`{p: v}`, an equality per entry) and its
    /// element-pattern `WHERE`.
    inline: Vec<(&'a SmallName, &'a Expr)>,
    element_where: Vec<&'a Expr>,
}

impl<'a> VarBinding<'a> {
    fn new(kind: EntityKind) -> Self {
        Self {
            kind,
            asserted: IdentHashSet::default(),
            inline: Vec::new(),
            element_where: Vec::new(),
        }
    }

    /// Every `WHERE` expression in scope for this variable: its element-pattern
    /// `WHERE`s followed by the clause's `WHERE`, if any.
    fn where_exprs<'b>(
        &'b self,
        clause_where: Option<&'a Expr>,
    ) -> impl Iterator<Item = &'a Expr> + 'b {
        self.element_where.iter().copied().chain(clause_where)
    }

    /// Whether the pattern itself or an in-scope `WHERE` serves the hint's
    /// label (node) or type (relationship).
    fn serves_label(&self, hint: &IndexHint, clause_where: Option<&'a Expr>) -> bool {
        self.asserted.contains(&hint.label)
            || (self.kind == EntityKind::Node
                && self
                    .where_exprs(clause_where)
                    .any(|expr| where_has_label(expr, &hint.variable, &hint.label)))
    }

    /// Whether every one of the hint's properties carries an index-servable
    /// predicate in the pattern's inline property map or an in-scope
    /// `WHERE` — a composite hint `(a, b)` needs both keys, each from any of
    /// those sources (live Neo4j 2026.11).
    fn serves_predicate(&self, hint: &IndexHint, clause_where: Option<&'a Expr>) -> bool {
        let caps = capabilities(hint.kind);
        hint.properties.iter().all(|property| {
            self.inline
                .iter()
                .any(|(key, value)| *key == property && admissible(Operand::Scalar(value), caps))
                || self
                    .where_exprs(clause_where)
                    .any(|expr| where_has_index_predicate(expr, &hint.variable, property, caps))
        })
    }
}

/// The graph pattern's variable bindings, one record per name.
#[derive(Default)]
struct PatternBindings<'a> {
    vars: IdentHashMap<SmallName, VarBinding<'a>>,
}

impl<'a> PatternBindings<'a> {
    fn of(patterns: &'a [PatternPath]) -> Self {
        let mut bindings = Self::default();
        for path in patterns {
            for element in &path.elements {
                bindings.bind(element);
            }
        }
        bindings
    }

    /// Bind one pattern element's variables, recursing into a quantified
    /// group (the one element walk both the flat and the nested view use).
    fn bind(&mut self, element: &'a PatternElement) {
        match element {
            PatternElement::Node(node) => self.bind_element(
                node.variable.as_ref(),
                EntityKind::Node,
                node.label_expr.as_ref(),
                &node.properties,
                node.where_expr.as_ref(),
            ),
            PatternElement::Relationship(rel) => self.bind_element(
                rel.variable.as_ref(),
                EntityKind::Relationship,
                rel.type_expr.as_ref(),
                &rel.properties,
                rel.where_expr.as_ref(),
            ),
            PatternElement::Quantified(qpp) => {
                for inner in &qpp.elements {
                    self.bind(inner);
                }
            }
        }
    }

    /// Record one element's assertions under its variable. A name bound
    /// as a node anywhere is a node binding (the type-conflict rule
    /// reports the mixed case; the hint only needs the label set), so a
    /// node binding replaces a relationship's type set and a later
    /// relationship adds nothing to a node.
    fn bind_element(
        &mut self,
        name: Option<&SmallName>,
        kind: EntityKind,
        asserted: Option<&LabelExpr>,
        properties: &'a [(SmallName, Expr)],
        where_expr: Option<&'a Expr>,
    ) {
        let Some(name) = name else { return };
        let var = self
            .vars
            .entry(name.clone())
            .or_insert_with(|| VarBinding::new(kind));
        // A node binding replaces everything a relationship of the same
        // name asserted; a later relationship adds nothing to a node.
        if kind == EntityKind::Node && var.kind == EntityKind::Relationship {
            *var = VarBinding::new(EntityKind::Node);
        }
        if kind == var.kind {
            if let Some(label_expr) = asserted {
                match kind {
                    EntityKind::Node => collect_servable_labels(label_expr, &mut var.asserted),
                    EntityKind::Relationship => {
                        collect_asserted_labels(label_expr, &mut var.asserted)
                    }
                }
            }
            var.inline.extend(properties.iter().map(|(k, v)| (k, v)));
            var.element_where.extend(where_expr);
        }
    }
}

/// What one label-expression collection counts: only the names the
/// expression *asserts* — a disjunction asserts none of its arms (any one
/// may hold) — or the names an index hint can be *served* through, where
/// a pattern label disjunction offers each arm (an index on an arm's
/// label serves that arm's rows, so `(n:Movie|Genre)` fulfils a hint on
/// `:Movie`, live Neo4j 2026.11). The one [`collect_labels`] match reads
/// this; the two named collectors below are its two entry points.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LabelMode {
    Asserted,
    Servable,
}

/// The label names a label expression asserts or serves, per `mode` — the
/// one match over the [`LabelExpr`] vocabulary both policies share (not
/// the canonical [`crate::ast::tree::walk_label_expr`], which visits
/// every node: these policies prune subtrees — under `Not` in both, a
/// disjunction's arms under `Asserted` — so the fold lives here).
fn collect_labels(expr: &LabelExpr, out: &mut IdentHashSet<SmallName>, mode: LabelMode) {
    match expr {
        LabelExpr::Label(name) => {
            out.insert(name.clone());
        }
        LabelExpr::And(parts) => {
            for part in parts {
                collect_labels(part, out, mode);
            }
        }
        // A conjunction asserts each conjunct under both policies; a
        // disjunction offers each arm only when arms serve.
        LabelExpr::Or(parts) => {
            if mode == LabelMode::Servable {
                for part in parts {
                    collect_labels(part, out, mode);
                }
            }
        }
        LabelExpr::Not(_) | LabelExpr::Wildcard | LabelExpr::Dynamic(_) => {}
    }
}

/// The label names a label expression *asserts*: a conjunction asserts each
/// conjunct, a disjunction asserts none of them (any one may hold), and a
/// negated or dynamic label asserts nothing usable for a hint. Read by the
/// relationship-type collector and the WHERE label-predicate check; the
/// node pattern collector reads [`collect_servable_labels`], the arm-aware
/// form, instead.
fn collect_asserted_labels(expr: &LabelExpr, out: &mut IdentHashSet<SmallName>) {
    collect_labels(expr, out, LabelMode::Asserted);
}

/// The label names a node pattern's label expression can serve an index
/// hint on: every name [`collect_asserted_labels`] would take, plus every
/// name inside a disjunction arm — an index on one arm's label serves that
/// arm's rows. A negated, wildcard or dynamic label serves nothing,
/// wherever it sits.
fn collect_servable_labels(expr: &LabelExpr, out: &mut IdentHashSet<SmallName>) {
    collect_labels(expr, out, LabelMode::Servable);
}

/// Whether the WHERE expression asserts `<var>:<label>` (Neo4j accepts a hint
/// whose label is supplied by a label predicate rather than the pattern),
/// descending only through conjunctions and parentheses so a mention under
/// `OR`, `NOT`, or `XOR` does not count as asserting the label.
fn where_has_label(expr: &Expr, variable: &SmallName, label: &SmallName) -> bool {
    expr_contains(
        expr,
        |parent, _| descends_in_where(parent, WhereDescent::Asserted),
        |node| match &node.kind {
            ExprKind::HasLabel(has_label) => {
                if has_label.negated
                    || !matches!(&has_label.expr.kind, ExprKind::Variable(name) if name == variable)
                {
                    return false;
                }
                let mut labels = IdentHashSet::default();
                collect_asserted_labels(&has_label.label_expr, &mut labels);
                labels.contains(label)
            }
            _ => false,
        },
        SubqueryDescent::Opaque,
    )
}

/// Whether a call is `id()` / `elementId()`, which cannot feed an index seek.
fn is_id_call(e: &Expr) -> bool {
    call_named(e, &["id", "elementid"]).is_some()
}

/// What an index of one [`IndexHintKind`] can serve: the single capability
/// table governing `IS NOT NULL`, spatial seeks (`point.withinBBox` and
/// bounded `point.distance`), and string-only restriction.
#[derive(Clone, Copy)]
struct HintCapabilities {
    is_not_null: bool,
    point_seek: bool,
    only_strings: bool,
}

fn capabilities(kind: IndexHintKind) -> HintCapabilities {
    match kind {
        IndexHintKind::Index => HintCapabilities {
            is_not_null: true,
            point_seek: true,
            only_strings: false,
        },
        IndexHintKind::RangeIndex => HintCapabilities {
            is_not_null: true,
            point_seek: false,
            only_strings: false,
        },
        IndexHintKind::TextIndex => HintCapabilities {
            is_not_null: false,
            point_seek: false,
            only_strings: true,
        },
        IndexHintKind::PointIndex => HintCapabilities {
            is_not_null: false,
            point_seek: true,
            only_strings: false,
        },
    }
}

/// The operand role an index-predicate value occupies: a single value
/// (comparison RHS, inline map value, distance bound) or an `IN` list.
#[derive(Clone, Copy)]
enum Operand<'a> {
    Scalar(&'a Expr),
    List(&'a Expr),
}

/// Whether an operand can feed the hinted index's seek: never an `id()` /
/// `elementId()` call, and for a string-only (`TEXT`) hint never a value (or
/// `IN` list holding an element) statically known not to be a `STRING`.
fn admissible(operand: Operand<'_>, caps: HintCapabilities) -> bool {
    let (expr, known_non_string) = match operand {
        Operand::Scalar(e) => (e, is_known_non_string(e)),
        Operand::List(e) => (e, list_holds_known_non_string(e)),
    };
    !is_id_call(expr) && (!caps.only_strings || !known_non_string)
}

/// Whether the WHERE clause contains a compatible index predicate on the
/// hinted `<variable>.<property>` an index of `caps` can serve.
fn where_has_index_predicate(
    expr: &Expr,
    variable: &SmallName,
    property: &SmallName,
    caps: HintCapabilities,
) -> bool {
    let target =
        |e: &Expr| var_property(e).is_some_and(|(var, prop)| var == variable && prop == property);
    // Only the top-level boolean structure is searched (see
    // `descends_in_where`); subquery bodies stay opaque: an
    // index predicate lives in this clause's own WHERE.
    expr_contains(
        expr,
        |parent, _| descends_in_where(parent, WhereDescent::Servable),
        |node| match &node.kind {
            ExprKind::Comparison(cmp) => comparison_serves_index(cmp, caps, &target),
            ExprKind::In(in_expr) => {
                target(&in_expr.expr) && admissible(Operand::List(&in_expr.list), caps)
            }
            ExprKind::StringMatch(m) => target(&m.left),
            // A RANGE index serves `IS NOT NULL` (live 2026.10.1); a TEXT
            // or POINT index hint does not, and `IS NULL` / `NOT x IS NULL`
            // stay unfulfillable under every kind.
            ExprKind::IsNull(n) => n.negated && caps.is_not_null && target(&n.expr),
            // A bounding-box predicate over the hinted property is a
            // point index seek; its corners may be any expression, and its
            // arity (3) matches the executor's spatial seek recognizer.
            ExprKind::FunctionCall(_) => {
                caps.point_seek
                    && matches!(
                        call_named(node, &["point.withinbbox"]),
                        Some([prop, _, _]) if target(prop)
                    )
            }
            _ => false,
        },
        SubqueryDescent::Opaque,
    )
}

/// Whether a comparison serves an index hint: `=`/`<`/`<=`/`>`/`>=` over the
/// hinted property and an admissible value (in either operand order), or —
/// when the hint supports spatial seeks — a bounded `point.distance` radius
/// check (`point.distance(n.p, origin) < d` / `<= d`, or mirrored `d > …` /
/// `d >= …`).
fn comparison_serves_index(
    cmp: &ComparisonExpr,
    caps: HintCapabilities,
    target: &impl Fn(&Expr) -> bool,
) -> bool {
    let distance_sides = match cmp.op {
        "=" => None,
        "<" | "<=" => Some((&cmp.left, &cmp.right)),
        ">" | ">=" => Some((&cmp.right, &cmp.left)),
        _ => return false,
    };
    let direct_seek = (target(&cmp.left) && admissible(Operand::Scalar(&cmp.right), caps))
        || (target(&cmp.right) && admissible(Operand::Scalar(&cmp.left), caps));
    direct_seek
        || (caps.point_seek
            && distance_sides.is_some_and(|(call_side, bound_side)| {
                admissible(Operand::Scalar(bound_side), caps)
                    && matches!(
                        call_named(call_side, &["point.distance"]),
                        Some([a, b]) if target(a) || target(b)
                    )
            }))
}

/// How far a `WHERE` search descends through the top-level boolean spine:
/// `Asserted` follows only `AND` and parentheses — a label mention under
/// `OR`, `NOT`, or `XOR` asserts nothing (the boolean-expression twin of
/// [`LabelMode::Asserted`]). `Servable` follows `AND`, `OR`, `NOT`, and
/// parentheses, stopping only at `XOR` and non-boolean wrappers (an index
/// predicate inside `OR` or `NOT` still serves a hint, live Neo4j 2026.11).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WhereDescent {
    Asserted,
    Servable,
}

fn descends_in_where(parent: &Expr, mode: WhereDescent) -> bool {
    let op = match &parent.kind {
        ExprKind::Paren(_) => return true,
        ExprKind::Binary(binary) => binary.op,
        ExprKind::Unary(unary) => unary.op,
        _ => return false,
    };
    match mode {
        WhereDescent::Asserted => op == "AND",
        // The XOR carve-out is this rule's own, not the AST vocabulary's:
        // an exclusive-or's operand is never asserted on its own, so a hint
        // under it is unfulfillable however the operands read.
        WhereDescent::Servable => is_boolean_operator(op) && op != "XOR",
    }
}

/// Whether `value` is statically known not to be a STRING: its static type
/// (a literal, or the plan-cache placeholder standing for one, ADR-0503) is
/// decided and is not `STRING`. A value of undecided type (a caller's
/// parameter, a variable, a property, a function result) may be a string at
/// run time, so a TEXT index hint over it stays fulfillable.
fn is_known_non_string(value: &Expr) -> bool {
    static_type_outside(value, &[LiteralValueKind::String]).is_some()
}

/// Whether an `IN` list holds an element statically known not to be a
/// STRING — a list literal or the plan-cache placeholder standing for one,
/// read through the shared list-element derivation; any other list spelling
/// is undecided.
fn list_holds_known_non_string(list: &Expr) -> bool {
    static_list_element_kinds(list).is_some_and(|kinds| {
        kinds
            .into_iter()
            .any(|kind| outside(kind, &[LiteralValueKind::String]).is_some())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn validate(query: &str) -> Result<(), String> {
        crate::validate::parse_and_validate(query, validate_index_hints)
    }

    /// 42N62: an index hint must name a variable the pattern binds (live
    /// Neo4j 2026.09).
    #[test]
    fn an_undefined_hint_variable_is_42n62() {
        let query =
            "MATCH (n:Person)-->() USING INDEX m:Person(name) WHERE n.name = 'kabam' RETURN n";
        let err = validate(query).unwrap_err();
        assert!(err.contains("not defined"), "{query}: {err}");
    }

    /// 42N76: an index hint must be fulfillable by the pattern's label and
    /// the WHERE predicate (all live Neo4j 2026.09).
    #[test]
    fn unfulfillable_index_hints_are_rejected() {
        for query in [
            // The pattern's node carries no hinted label.
            "MATCH (n) USING INDEX n:Person(name) WHERE n.name = 'Johan' RETURN n",
            "MATCH (n) USING INDEX n:N(prop) WHERE n:B AND n.prop = 'hello' RETURN n",
            // The label matches only case-insensitively.
            "MATCH (n:Person) USING INDEX n:person(name) WHERE n.name = 'Johan' RETURN n",
            // The predicate uses a different property.
            "MATCH (n:Person) USING INDEX n:Person(name) WHERE n.lastname = 'Teleman' RETURN n",
            // The hinted variable is a relationship.
            "MATCH ()-[n]-() USING INDEX n:Person(name) WHERE n.name = 'Johan' RETURN n",
            // `id()`/`elementId()` is not an index-usable value.
            "MATCH (n:Person) USING INDEX n:Person(id) WHERE n.id = id(n) RETURN n",
            "MATCH (n:Person) USING INDEX n:Person(id) WHERE n.id = elementId(n) RETURN n",
            // A RANGE or TEXT hint is not a point seek: a bounding box or
            // distance radius does not fulfil it (one row per kind).
            "MATCH (p:Label) USING RANGE INDEX p:Label(prop) \
             WHERE point.withinBBox(p.prop, point({x:1, y:1}), point({x:2, y:2})) RETURN p",
            "MATCH (p:Label) USING TEXT INDEX p:Label(prop) \
             WHERE point.withinBBox(p.prop, point({x:1, y:1}), point({x:2, y:2})) RETURN p",
            "MATCH (p:Label) USING RANGE INDEX p:Label(prop) \
             WHERE point.distance(p.prop, point({x:1, y:1})) < 5.0 RETURN p",
            "MATCH (p:Label) USING TEXT INDEX p:Label(prop) \
             WHERE point.distance(p.prop, point({x:1, y:1})) < 5.0 RETURN p",
            // Unbounded `point.distance` (`>` / `=`) is not a point seek.
            "MATCH (p:Label) USING POINT INDEX p:Label(prop) \
             WHERE point.distance(p.prop, point({x:1, y:1})) > 5.0 RETURN p",
            "MATCH (p:Label) USING POINT INDEX p:Label(prop) \
             WHERE point.distance(p.prop, point({x:1, y:1})) = 5.0 RETURN p",
            // Malformed `point.withinBBox` arity is not a point seek.
            "MATCH (p:Label) USING POINT INDEX p:Label(prop) \
             WHERE point.withinBBox(p.prop) RETURN p",
            // A relationship hint whose pattern carries another type.
            "MATCH ()-[r:OTHER]->() USING INDEX r:REL(age) WHERE r.age > 1 RETURN r",
            // An inline map on another property, or an id() value, does not
            // serve the hinted property.
            "MATCH (n:Person {lastname: 'T'}) USING INDEX n:Person(name) RETURN n",
            "MATCH (n:Person {id: id(n)}) USING INDEX n:Person(id) RETURN n",
            // `IN` over an id() list is no index seek either.
            "MATCH (n:Person) USING INDEX n:Person(id) WHERE n.id IN id(n) RETURN n",
            // A TEXT hint over an inline map holding a non-string.
            "MATCH (n:Person {name: 1}) USING TEXT INDEX n:Person(name) RETURN n",
            // The inline map belongs to the other node.
            "MATCH (n:Person), (m:Person {name: 'J'}) USING INDEX n:Person(name) RETURN n",
            // No compatible predicate at all.
            "MATCH (n:Person) USING INDEX n:Person(age) RETURN n",
            // `IS NULL` is not index-servable; live rejects the `NOT … IS NULL`
            // spelling too (the same meaning as `IS NOT NULL`, still 42N76).
            "MATCH (n:User) USING INDEX n:User(email) WHERE n.email IS NULL RETURN n",
            "MATCH (n:User) USING INDEX n:User(email) WHERE NOT n.email IS NULL RETURN n",
            // A TEXT or POINT index hint is not served by `IS NOT NULL`.
            "MATCH (n:User) USING TEXT INDEX n:User(email) WHERE n.email IS NOT NULL RETURN n",
            "MATCH (n:User) USING POINT INDEX n:User(loc) WHERE n.loc IS NOT NULL RETURN n",
            // A disjunctive label *predicate* asserts no single label (the
            // pattern's own disjunction is the accepted arm form, in the
            // accepted table below).
            "MATCH (n) USING INDEX n:A(p) WHERE n:A|B AND n.p = 1 RETURN n",
            // A label predicate under `OR` or `NOT` asserts nothing either.
            "MATCH (n) USING INDEX n:A(p) WHERE n:A OR n.p = 1 RETURN n",
            "MATCH (n) USING INDEX n:A(p) WHERE (n:A OR n:B) AND n.p = 1 RETURN n",
            "MATCH (n) USING INDEX n:A(p) WHERE NOT n:A AND n.p = 1 RETURN n",
            "MATCH (n) USING INDEX n:A(p) WHERE NOT (n:A) AND n.p = 1 RETURN n",
            // A pattern label disjunction serves only its arms' labels: the
            // hinted label is not an arm, or is only case-insensitively
            // equal to one, or sits under a negation or a wildcard.
            "MATCH (n:Person|Genre) USING INDEX n:Movie(title) \
             WHERE n.title = 'Heat' RETURN n",
            "MATCH (n:movie|Genre) USING INDEX n:Movie(title) \
             WHERE n.title = 'Heat' RETURN n",
            "MATCH (n:!Movie|Genre) USING INDEX n:Movie(title) \
             WHERE n.title = 'Heat' RETURN n",
            "MATCH (n:%) USING INDEX n:Movie(title) WHERE n.title = 'Heat' RETURN n",
            // The property occurs only under `XOR` or inside a non-boolean
            // expression: not a top-level predicate (live 2026.11).
            "MATCH (n:Movie) USING INDEX n:Movie(title) \
             WHERE (false XOR n.title = 'Heat') RETURN n",
            "MATCH (n:Movie) USING INDEX n:Movie(title) \
             WHERE n.title = 'Heat' XOR n.title = 'Alien' RETURN n",
            "MATCH (n:Movie) USING INDEX n:Movie(title) \
             WHERE CASE WHEN n.title = 'Heat' THEN true ELSE false END RETURN n",
            "MATCH (n:Movie) USING INDEX n:Movie(title) WHERE (n.title = 'Heat') = true RETURN n",
            // A TEXT hint compared against a value known not to be a string
            // (live 2026.11): a number, a signed number, a list holding a
            // non-string, a null.
            "MATCH (n:Person) USING TEXT INDEX n:Person(age) WHERE n.age = 30 RETURN n",
            "MATCH (n:Person) USING TEXT INDEX n:Person(age) WHERE 30 = n.age RETURN n",
            "MATCH (n:Person) USING TEXT INDEX n:Person(age) WHERE n.age = -30 RETURN n",
            "MATCH (n:Person) USING TEXT INDEX n:Person(age) WHERE n.age > 30 RETURN n",
            "MATCH (n:Person) USING TEXT INDEX n:Person(name) WHERE n.name = null RETURN n",
            "MATCH (n:Person) USING TEXT INDEX n:Person(name) \
             WHERE n.name IN ['Alice', null] RETURN n",
            "MATCH (n:Person) USING TEXT INDEX n:Person(name) WHERE n.name IN [null] RETURN n",
            "MATCH (n:Person) USING TEXT INDEX n:Person(name) WHERE n.name IN [1, 2] RETURN n",
            // A composite hint needs a predicate on every key (live 2026.11):
            // one key alone, inline or in WHERE, the other only under XOR,
            // on another variable, or against an id() value.
            "MATCH (n:Comp) USING INDEX n:Comp(a, b) WHERE n.a = 1 RETURN n",
            "MATCH (n:Comp) USING INDEX n:Comp(a, b) WHERE n.b = 'a' RETURN n",
            "MATCH (n:Comp) USING RANGE INDEX n:Comp(a, b) WHERE n.a = 1 RETURN n",
            "MATCH (n:Comp {a: 1}) USING INDEX n:Comp(a, b) RETURN n",
            "MATCH (n:Comp) USING INDEX n:Comp(a, b) WHERE n.a = 1 AND n.a = 2 RETURN n",
            "MATCH (n:Comp) USING INDEX n:Comp(a, b) \
             WHERE n.a = 1 AND (n.b = 'a' XOR false) RETURN n",
            "MATCH (n:Comp), (m:Comp) USING INDEX n:Comp(a, b) \
             WHERE n.a = 1 AND m.b = 'a' RETURN n",
            "MATCH (n:Comp) USING INDEX n:Comp(a, b) WHERE n.a = 1 AND n.b = id(n) RETURN n",
            "MATCH ()-[r:R]->() USING INDEX r:R(a, b) WHERE r.a = 1 RETURN r",
        ] {
            let err = validate(query).unwrap_err();
            assert!(err.contains("cannot be fulfilled"), "{query}: {err}");
        }
    }

    /// The fulfillable shapes stay accepted: label on the pattern or
    /// asserted by a conjunction in WHERE, and an equality/range/IN/string
    /// predicate on the hinted property. The RANGE INDEX, TEXT INDEX, and
    /// POINT INDEX hints pass through the same battery; `IS NOT NULL` (plain
    /// and RANGE serve it, TEXT and POINT do not) and spatial seeks (plain
    /// and POINT hints only) are the predicates the kinds disagree on — the
    /// refusals are pinned in the rejected table.
    #[test]
    fn fulfillable_index_hints_are_accepted() {
        for query in [
            "MATCH (n:Person) USING INDEX n:Person(age) WHERE n.age = 30 RETURN n",
            "MATCH (n) USING INDEX n:Person(name) WHERE n:Person AND n.name = 'Johan' RETURN n",
            "MATCH (n) USING INDEX n:Person(name) WHERE (n:Person) AND n.name = 'Johan' RETURN n",
            // The label supplied by an element-pattern `WHERE`.
            "MATCH (n WHERE n:Person) USING INDEX n:Person(name) WHERE n.name = 'J' RETURN n",
            "MATCH (n:Person) USING INDEX n:Person(name) WHERE n.name STARTS WITH 'J' RETURN n",
            "MATCH (n:Person) USING INDEX n:Person(name) WHERE n.name IN ['a', 'b'] RETURN n",
            "MATCH (n:Person) USING INDEX n:Person(age) WHERE n.age > 30 RETURN n",
            // `IS NOT NULL` is served from a RANGE index.
            "MATCH (n:User) USING INDEX n:User(email) WHERE n.email IS NOT NULL RETURN n",
            "OPTIONAL MATCH (n:User) USING INDEX n:User(email) WHERE n.email IS NOT NULL RETURN n",
            "MATCH (n:User) USING RANGE INDEX n:User(email) WHERE n.email IS NOT NULL RETURN n",
            // A relationship hint names the type of its relationship pattern.
            "MATCH ()-[r:REL]->() USING INDEX r:REL(age) WHERE r.age > 1 RETURN r",
            // A bounding box over the hinted point property, corners free.
            "MATCH (p:Label) USING INDEX SEEK p:Label(prop) \
             WHERE point.withinBBox(p.prop, point({x:1, y:1}), point({x:2, y:2})) RETURN p",
            // An inline property map is an equality on its property.
            "MATCH (n:Person {name: 'Johan'}) USING INDEX n:Person(name) RETURN n",
            "MATCH (n:Person {name: $name}) USING INDEX n:Person(name) RETURN n",
            "MATCH (n:Person {age: 30, name: 'J'}) USING INDEX n:Person(name) RETURN n",
            "MATCH ()-[r:REL {age: 5}]->() USING INDEX r:REL(age) RETURN r",
            // Element-pattern WHERE carries the predicate too.
            "MATCH (n:Person WHERE n.age > 30) USING INDEX n:Person(age) RETURN n",
            // The LOAD CSV shape: two hinted nodes, each with an inline map.
            "MATCH (l:Login {loginId: line.u}), (p:Permission {platformId: line.p}) \
             USING INDEX l:Login(loginId) USING INDEX p:Permission(platformId) RETURN l",
            // A conjunctive label expression asserts both labels.
            "MATCH (n:A&B) USING INDEX n:A(p) WHERE n.p = 1 RETURN n",
            // A pattern label disjunction serves a hint on an arm's label
            // (live 2026.11): the plain and RANGE spellings, the
            // composition with the `IS NOT NULL` predicate, and an arm's
            // own conjunct (the arm rule's reach, not a live shape).
            "MATCH (n:Movie|Genre) USING INDEX n:Movie(title) \
             WHERE n.title = 'Heat' RETURN n",
            "MATCH (n:Movie|Genre) USING RANGE INDEX n:Movie(title) \
             WHERE n.title = 'Heat' RETURN n",
            "MATCH (n:Movie|Genre) USING INDEX n:Movie(title) \
             WHERE n.title IS NOT NULL RETURN n",
            "MATCH (n:(Movie&Action)|Genre) USING INDEX n:Movie(title) \
             WHERE n.title = 'Heat' RETURN n",
            // The range-typed spelling: the LABS-1600 repro's shape.
            "MATCH (n:L1) USING RANGE INDEX n:L1(p1) WHERE n.p1 = 1 RETURN n",
            "MATCH (n:Person) USING RANGE INDEX n:Person(age) WHERE n.age > 30 RETURN n",
            // The text-typed spelling: the LABS-1608 repro's CONTAINS
            // shape, and an equality or `IN` against a string (or a value
            // that may be one at run time).
            "MATCH (n:L1) USING TEXT INDEX n:L1(p1) WHERE n.p1 CONTAINS 'a' RETURN n",
            "MATCH (n:Person) USING TEXT INDEX n:Person(name) WHERE n.name = 'Alice' RETURN n",
            "MATCH (n:Person) USING TEXT INDEX n:Person(name) WHERE n.name = $name RETURN n",
            "MATCH (n:Person) USING TEXT INDEX n:Person(name) \
             WHERE n.name IN ['Alice', 'Bob'] RETURN n",
            "MATCH (n:Person) USING TEXT INDEX n:Person(name) WHERE n.name IN $names RETURN n",
            // The point-typed spelling: equality, bounding box, bounded
            // distance (both directions), inline map, and label disjunction.
            "MATCH (n:PtC) USING POINT INDEX n:PtC(v) \
             WHERE n.v = point({x: 1.0, y: 2.0}) RETURN n",
            "MATCH (p:Label) USING POINT INDEX p:Label(prop) \
             WHERE point.withinBBox(p.prop, point({x:1, y:1}), point({x:2, y:2})) RETURN p",
            "MATCH (p:Label) USING POINT INDEX p:Label(prop) \
             WHERE point.distance(p.prop, point({x:1, y:1})) < 5.0 RETURN p",
            "MATCH (p:Label) USING POINT INDEX p:Label(prop) \
             WHERE 5.0 >= point.distance(point({x:1, y:1}), p.prop) RETURN p",
            "MATCH (n:PtC {v: point({x: 1.0, y: 2.0})}) USING POINT INDEX n:PtC(v) RETURN n",
            "MATCH (n:PtC|Other) USING POINT INDEX n:PtC(v) \
             WHERE n.v = point({x: 1.0, y: 2.0}) RETURN n",
            // The predicate reached through `AND`, `OR`, `NOT` and
            // parentheses is top-level (live 2026.11).
            "MATCH (n:Movie) USING INDEX n:Movie(title) \
             WHERE n.title = 'Heat' OR n.title = 'Alien' RETURN n",
            "MATCH (n:Movie) USING INDEX n:Movie(title) WHERE NOT (n.title = 'Heat') RETURN n",
            "MATCH (n:Movie) USING INDEX n:Movie(title) \
             WHERE (n.released > 1990 AND (n.title = 'Heat' OR false)) RETURN n",
            // A composite hint served on every key, each from any source:
            // WHERE, inline map, element WHERE, in either hint order, and
            // through AND, OR and NOT (live 2026.11).
            "MATCH (n:Comp) USING INDEX n:Comp(a, b) WHERE n.a = 1 AND n.b = 'a' RETURN n",
            "MATCH (n:Comp) USING INDEX n:Comp(b, a) WHERE n.a = 1 AND n.b = 'a' RETURN n",
            "MATCH (n:Comp {a: 1}) USING INDEX n:Comp(a, b) WHERE n.b = 'a' RETURN n",
            "MATCH (n:Comp {a: 1, b: 'a'}) USING INDEX n:Comp(a, b) RETURN n",
            "MATCH (n:Comp WHERE n.a = 1) USING INDEX n:Comp(a, b) WHERE n.b = 'a' RETURN n",
            "MATCH (n:Comp) USING INDEX n:Comp(a, b) \
             WHERE n.a IS NOT NULL AND n.b IS NOT NULL RETURN n",
            "MATCH (n:Comp) USING INDEX n:Comp(a, b) WHERE n.a IN [1] AND n.b > 'a' RETURN n",
            "MATCH (n:Comp) USING INDEX n:Comp(a, b) \
             WHERE n.a = 1 AND n.b STARTS WITH 'a' RETURN n",
            "MATCH (n:Comp) USING INDEX n:Comp(a, b) \
             WHERE (n.a = 1 AND n.b = 'a') OR (n.a = 2 AND n.b = 'b') RETURN n",
            "MATCH (n:Comp) USING INDEX n:Comp(a, b) WHERE NOT n.a = 1 AND n.b = 'a' RETURN n",
            "MATCH (n:Comp) USING RANGE INDEX n:Comp(a, b) WHERE n.a = 1 AND n.b = 'a' RETURN n",
            "MATCH (n:Comp) USING INDEX n:Comp(a, a) WHERE n.a = 1 RETURN n",
            "MATCH ()-[r:R]->() USING INDEX r:R(a, b) WHERE r.a = 1 AND r.b = 2 RETURN r",
            "MATCH ()-[r:R {a: 1}]->() USING INDEX r:R(a, b) WHERE r.b = 2 RETURN r",
        ] {
            assert!(validate(query).is_ok(), "{query}: {:?}", validate(query));
        }
    }

    /// 42N76 renders the hint as written: a typed hint (`RANGE INDEX`,
    /// `TEXT INDEX`, `POINT INDEX`) that cannot be served names its own
    /// spelling, not the plain one — one row per spelling, so a new kind is
    /// a row here, not a copy of the test.
    #[test]
    fn an_unfulfillable_typed_hint_names_its_spelling() {
        for spelling in ["RANGE INDEX", "TEXT INDEX", "POINT INDEX"] {
            let err = validate(&format!(
                "MATCH (n:Person) USING {spelling} n:Person(name) \
                 WHERE n.lastname = 'Teleman' RETURN n"
            ))
            .unwrap_err();
            assert!(
                err.contains(&format!(
                    "USING {spelling} n:Person(name) cannot be fulfilled"
                )),
                "{spelling}: {err}"
            );
        }
    }
}
