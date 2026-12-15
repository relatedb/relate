//! Inline expansion of an expression-bodied local function into its call
//! site's expression (REL8-2977).
//!
//! `DEFINE FUNCTION f(x) = <expr>` called as `f(a)` needs no subquery: the
//! body is a value expression over its own parameters, so the call becomes
//! the body with each parameter replaced by its argument. An eligible body
//! is a *binder-free* expression whose only variables are the function's
//! parameters (no comprehension, quantifier, `reduce`, pattern, subquery,
//! aggregate or map projection). With nothing in the body that can bind or
//! capture a name, the replacement is capture-free by construction, so no
//! scope engine is needed. Every other body keeps the subquery rewrite
//! (`rewrite.rs`) unchanged.
//!
//! Call-by-value is kept (each argument evaluates once per call, in
//! argument order):
//!
//! ```text
//! f(a)                  a trivial: a variable, literal, `$param` or a
//!   => <body[x := a]>   property chain over one -- pure and cheap, so
//!                       duplicating it into several uses is unobservable
//!
//! f(g(a))               any other argument is bound once through a
//!   => head([_lc1 IN [g(a)] | <body[x := _lc1]>])      fresh-named
//!                       one-element comprehension; the fresh name cannot
//!                       collide with anything the argument references
//! ```
//!
//! Neither shape runs a nested statement pass, so neither consumes the
//! nested-evaluation budget (ADR-0395).
//!
//! Two entry points: [`as_expression_body`] normalises a definition's body when
//! it is registered, turning a braced `{ RETURN <expr> LIMIT 1 }` function
//! body into the expression body `= <expr>` (ADR-0924), and [`inlinable`] /
//! `inline_function_body` expand an eligible body at each call site.

use relate_names::SmallName;
use relate_parser::{
    Expr, ExprEdge, ExprEdgeMut, ExprKind, FunctionCallExpr, LabelExpr, ListComprehensionExpr,
    LiteralValue, LocalCallableKind, LocalDefinitionBody, LocalParam,
};

use relate_core::Result;

use crate::ident_hash::IdentHashSet;

use super::Resolver;
use crate::ast::boolean_slot::is_boolean_operator;

/// Whether `body` can be expanded into a call site: every node is an
/// allow-listed pure scalar form, every variable is a parameter, and
/// there is no pattern, subquery, aggregate or dynamic label. The allow-list
/// (not a deny-list) is deliberate: a later `Expr` variant is ineligible
/// until someone decides otherwise, and an ineligible body keeps the
/// subquery rewrite, so a miss costs speed, never meaning. A parameter
/// that declares a type is likewise ineligible: the inline expansion has
/// no scope clause to carry the typed import through, so the call keeps
/// the subquery rewrite whose import binding enforces the declared type
/// per row.
pub(super) fn inlinable(body: &Expr, params: &[LocalParam]) -> bool {
    // Eligibility, use counting and substitution scan the parameter list per
    // variable node: a huge parameter list keeps the subquery rewrite.
    params.len() <= MAX_INLINE_PARAMS
        && params.iter().all(|param| param.type_expr.is_none())
        && inlinable_body(body, params)
}

fn inlinable_body(body: &Expr, params: &[LocalParam]) -> bool {
    let node_ok = match &body.kind {
        ExprKind::Variable(name) => params.iter().any(|param| param.name == *name),
        ExprKind::FunctionCall(call) => {
            // `DISTINCT` on a non-aggregate keeps the rewrite, which raises its
            // authored error for it.
            !call.distinct && !call.name.with_str(crate::agg::is_aggregate_name)
        }
        ExprKind::Literal(_)
        | ExprKind::Parameter(_)
        | ExprKind::List(_)
        | ExprKind::Map(_)
        | ExprKind::StringInterp(_)
        | ExprKind::Property(_)
        | ExprKind::Binary(_)
        | ExprKind::Unary(_)
        | ExprKind::Comparison(_)
        | ExprKind::In(_)
        | ExprKind::IsNull(_)
        | ExprKind::IsType(_)
        | ExprKind::IsNormalized(_)
        | ExprKind::ChronologicalCompare(_)
        | ExprKind::StringMatch(_)
        | ExprKind::Case(_)
        | ExprKind::Subscript(_)
        | ExprKind::HasLabel(_)
        | ExprKind::Paren(_) => true,
        // Binders, patterns, subqueries, aggregation markers, map
        // projections (whose bare-variable items read the scope by name),
        // and every form not listed above.
        _ => false,
    };
    node_ok
        && body
            .try_for_each_edge(|edge| match edge {
                ExprEdge::Expr(child) if inlinable_body(child, params) => Ok(()),
                ExprEdge::Label(label) if label_is_static(label) => Ok(()),
                ExprEdge::Expr(_)
                | ExprEdge::Label(_)
                | ExprEdge::Pattern(_)
                | ExprEdge::Subquery(_) => Err(()),
            })
            .is_ok()
}

/// A label expression made of names only: no `$(…)` atom, so it carries no
/// expression (and no variable) of its own.
fn label_is_static(label: &LabelExpr) -> bool {
    match label {
        LabelExpr::Label(_) | LabelExpr::Wildcard => true,
        LabelExpr::Dynamic(_) => false,
        LabelExpr::Not(inner) => label_is_static(inner),
        LabelExpr::And(parts) | LabelExpr::Or(parts) => parts.iter().all(label_is_static),
    }
}

/// The most parameters an inlined function may declare.
const MAX_INLINE_PARAMS: usize = 64;

/// The most bound arguments one inlined call may carry; each is one
/// `head([…])` nesting level in the expansion, so the cap bounds its depth.
const MAX_BOUND_ARGS: usize = 16;

/// The longest string literal substituted into several uses.
const MAX_SUBSTITUTED_STRING: usize = 64;

/// An argument whose evaluation can raise an error (a property read off a
/// non-map, a parameter nobody supplied). Substituting it moves or drops
/// that evaluation, so it is only substituted where the body evaluates it
/// unconditionally.
fn is_fallible(arg: &Expr) -> bool {
    match &arg.kind {
        ExprKind::Parameter(_) | ExprKind::Property(_) => true,
        ExprKind::Paren(inner) => is_fallible(inner),
        _ => false,
    }
}

/// Whether the body can skip or reorder the evaluation of a subexpression:
/// a `CASE` arm, a boolean operator (`AND`/`OR` skip an operand; `XOR` and
/// `NOT` ride the one operator table, conservatively), or `coalesce`.
fn evaluates_conditionally(body: &Expr) -> bool {
    let here = match &body.kind {
        ExprKind::Case(_) => true,
        ExprKind::Binary(b) => is_boolean_operator(b.op),
        ExprKind::FunctionCall(call) => call.name.with_str(|n| n.eq_ignore_ascii_case("coalesce")),
        _ => false,
    };
    here || body
        .try_for_each_edge(|edge| match edge {
            ExprEdge::Expr(child) if evaluates_conditionally(child) => Err(()),
            ExprEdge::Expr(_)
            | ExprEdge::Label(_)
            | ExprEdge::Pattern(_)
            | ExprEdge::Subquery(_) => Ok(()),
        })
        .is_err()
}

/// Calls `visit` on `expr` and every expression below it, pre-order. The one
/// walk the counting and collecting folds below ride (expression edges
/// only; patterns, subqueries and labels carry no `Expr` of an eligible
/// body or closed argument).
fn for_each_node(expr: &Expr, visit: &mut impl FnMut(&Expr)) {
    visit(expr);
    let Ok(()) = expr.try_for_each_edge::<std::convert::Infallible>(|edge| {
        if let ExprEdge::Expr(child) = edge {
            for_each_node(child, visit);
        }
        Ok(())
    });
}

/// How many times `body` reads the variable `name`.
fn uses_of(body: &Expr, name: &SmallName) -> u32 {
    let mut count = 0u32;
    for_each_node(body, &mut |node| {
        count += u32::from(matches!(&node.kind, ExprKind::Variable(v) if v == name));
    });
    count
}

/// Every variable `expr` reads. Deliberately not the scope-aware
/// `ast::collect` helper: that one skips children a binder introduces,
/// and a binder-avoiding name must avoid every spelling.
fn collect_variables(expr: &Expr, out: &mut IdentHashSet<SmallName>) {
    for_each_node(expr, &mut |node| {
        if let ExprKind::Variable(name) = &node.kind {
            out.insert(name.clone());
        }
    });
}

/// The node count of `expr`: what one substituted copy of it adds to the
/// expansion budget (the same one-per-expression-node unit `body_weight`
/// charges for an expression body).
fn node_count(expr: &Expr) -> u32 {
    let mut count = 0u32;
    for_each_node(expr, &mut |_| count = count.saturating_add(1));
    count
}

/// Whether an argument is a closed expression: no pattern, subquery, map
/// projection or dynamic label anywhere, so every variable it reads is a visible
/// `ExprKind::Variable`.
fn is_closed(arg: &Expr) -> bool {
    // A map projection's bare item (`m{x}`) reads the scope by name and is
    // no `Expr` edge, so a binder could capture it: the argument keeps the
    // subquery rewrite (the same exclusion `inlinable` makes for a body).
    if matches!(&arg.kind, ExprKind::MapProjection(_)) {
        return false;
    }
    arg.try_for_each_edge(|edge| match edge {
        ExprEdge::Expr(child) if is_closed(child) => Ok(()),
        ExprEdge::Label(label) if label_is_static(label) => Ok(()),
        ExprEdge::Expr(_) | ExprEdge::Label(_) | ExprEdge::Pattern(_) | ExprEdge::Subquery(_) => {
            Err(())
        }
    })
    .is_ok()
}

/// An argument whose duplication into several uses is unobservable: pure
/// (a variable, literal, `$param`, or a property read off one) and cheap.
/// Anything else is evaluated once and bound.
fn is_trivial(arg: &Expr) -> bool {
    match &arg.kind {
        // A long string literal is cloned per use, so it is bound once
        // instead: the clone stays bounded by the body's charged node
        // weight times a constant.
        ExprKind::Literal(LiteralValue::String(text)) => text.len() <= MAX_SUBSTITUTED_STRING,
        ExprKind::Variable(_) | ExprKind::Literal(_) | ExprKind::Parameter(_) => true,
        ExprKind::Paren(inner) => is_trivial(inner),
        ExprKind::Property(access) => access.key_expr.is_none() && is_trivial(&access.expr),
        _ => false,
    }
}

/// Replaces every parameter variable in `expr` by its mapped expression in
/// one pass. The replacement is not itself revisited, so a swap
/// (`f(b, a)` for parameters `(a, b)`) stays simultaneous. Eligible bodies
/// have only expression edges; the structural edges cannot occur.
fn substitute(expr: &mut Expr, map: &[(SmallName, Expr)]) {
    if let ExprKind::Variable(name) = &expr.kind {
        if let Some((_, replacement)) = map.iter().find(|(param, _)| param == name) {
            *expr = replacement.clone();
        }
        return;
    }
    let Ok(()) = expr.try_for_each_edge_mut::<std::convert::Infallible>(|edge| {
        if let ExprEdgeMut::Expr(child) = edge {
            substitute(child, map);
        }
        Ok(())
    });
}

/// The body a function is registered with: a braced `{ RETURN <expr> [AS a]
/// LIMIT 1 }` body becomes the expression body `= <expr>` and takes the
/// inline path (ADR-0924); every other body, and every procedure, is
/// returned unchanged.
///
/// The shape that qualifies is `validate::plain_single_row`'s, its one home.
/// Such a body emits exactly one row holding `<expr>`; the alias is not
/// visible outside the body, so it is dropped.
pub(super) fn as_expression_body(
    kind: LocalCallableKind,
    body: LocalDefinitionBody,
) -> LocalDefinitionBody {
    if let (LocalCallableKind::Function, LocalDefinitionBody::Query(query)) = (kind, &body) {
        if let Some(expr) = super::validate::plain_single_row(query) {
            return LocalDefinitionBody::Expression(expr.clone());
        }
    }
    body
}

impl Resolver {
    /// The expansion of one call of an [`inlinable`] body with its completed
    /// argument list: trivial arguments substituted (each copy charged to
    /// the expansion budget), every other argument bound once by a
    /// fresh-named one-element comprehension (nested in argument order, so
    /// evaluation order matches the call). `None` leaves the call to the
    /// subquery rewrite: an argument holding a pattern or subquery, or more
    /// bound arguments than [`MAX_BOUND_ARGS`] (each is one nesting level).
    pub(super) fn inline_function_body(
        &mut self,
        params: &[LocalParam],
        body: &Expr,
        args: &[Expr],
    ) -> Result<Option<Expr>> {
        // An aggregate argument stays inside the subquery of the rewrite:
        // bound by a comprehension it would become an aggregate item of the
        // enclosing projection and regroup it.
        if !args.iter().all(is_closed) || args.iter().any(crate::agg::contains_aggregation_anywhere)
        {
            return Ok(None);
        }
        let conditional = evaluates_conditionally(body);
        let uses: Vec<u32> = params.iter().map(|p| uses_of(body, &p.name)).collect();
        // Decided last argument first: a substituted argument is evaluated
        // inside the body, after every bound one, so a fallible argument
        // with a bound argument after it is bound too, keeping the failure
        // that call order would observe first.
        let mut substituted = vec![false; args.len()];
        let mut later_bound = false;
        for i in (0..args.len()).rev() {
            substituted[i] = uses[i] > 0
                && is_trivial(&args[i])
                && !(is_fallible(&args[i]) && (conditional || later_bound));
            later_bound |= !substituted[i];
        }
        if substituted.iter().filter(|&&s| !s).count() > MAX_BOUND_ARGS {
            return Ok(None);
        }
        let mut mentioned = IdentHashSet::default();
        for arg in args {
            collect_variables(arg, &mut mentioned);
        }
        let mut map: Vec<(SmallName, Expr)> = Vec::with_capacity(params.len());
        let mut bound: Vec<(SmallName, Expr)> = Vec::new();
        for (i, (param, arg)) in params.iter().zip(args).enumerate() {
            // An unused parameter still evaluates its argument once (an
            // undefined variable or a failing read is an error today), so
            // it is bound, not dropped.
            if substituted[i] {
                self.charge_weight(uses[i].saturating_mul(node_count(arg)))?;
                map.push((param.name.clone(), arg.clone()));
            } else {
                let temp = self.next_internal_name_avoiding(&mentioned);
                map.push((
                    param.name.clone(),
                    Expr::unspanned(ExprKind::Variable(temp.clone())),
                ));
                bound.push((temp, arg.clone()));
            }
        }
        let mut expanded = body.clone();
        substitute(&mut expanded, &map);
        for (temp, arg) in bound.into_iter().rev() {
            expanded = Expr::unspanned(ExprKind::FunctionCall(FunctionCallExpr {
                name: "head".into(),
                args: vec![Expr::unspanned(ExprKind::ListComprehension(Box::new(
                    ListComprehensionExpr {
                        variable: temp,
                        list_expr: Expr::unspanned(ExprKind::List(vec![arg])),
                        where_expr: None,
                        map_expr: Some(expanded),
                    },
                )))],
                distinct: false,
            }));
        }
        Ok(Some(expanded))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(count: usize) -> Vec<LocalParam> {
        (0..count)
            .map(|i| LocalParam {
                name: SmallName::from_name(&format!("p{i}")),
                type_expr: None,
                default: None,
            })
            .collect()
    }

    #[test]
    fn a_procedure_body_is_never_an_expression_body() {
        // Only a function's braced `RETURN … LIMIT 1` is the expression
        // `= <expr>`; the same body of a procedure keeps its rows.
        let stmt = relate_parser::parse(
            "DEFINE PROCEDURE p(x) :: (a) { RETURN x AS a LIMIT 1 } CALL p(1) YIELD a RETURN a",
        )
        .expect("parses");
        let definition = &stmt.definitions[0];
        assert!(matches!(
            as_expression_body(definition.kind, definition.body.clone()),
            LocalDefinitionBody::Query(_)
        ));
    }

    #[test]
    fn the_parameter_cap_is_the_only_gate_between_64_and_65_parameters() {
        // The body is one parameter read, so eligibility rests on the
        // parameter count alone.
        let body = Expr::unspanned(ExprKind::Variable(SmallName::from_name("p0")));
        assert!(inlinable(&body, &params(MAX_INLINE_PARAMS)));
        assert!(!inlinable(&body, &params(MAX_INLINE_PARAMS + 1)));
    }
}
