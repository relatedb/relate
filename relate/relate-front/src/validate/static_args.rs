//! The statically-typed builtin arguments beyond the literal the argument
//! itself spells: the scope-ordered pass that types a call's arguments
//! through the bindings and parameters the statement carries — a
//! pattern-bound entity (`toUpper(r)`), a variable projected from a
//! statically-known expression (`WITH 1 AS x RETURN toUpper(x)`, an
//! `UNWIND`/`FOR` element from a homogeneous list), a call's declared
//! return type (`toUpper(date())`), and a bound parameter (`toUpper($p)`
//! with `p = 1`, live's sentence naming the parameter). Live Neo4j
//! 2026.10.1 answers every one of those during semantic analysis
//! (`SyntaxError` 22G03, `Type mismatch: expected … but was …`), whatever
//! the row count; an argument only a row decides (a property read, a
//! runtime-typed variable) keeps the runtime type error.
//!
//! The per-call rule itself is one function,
//! [`check_static_input_call`], judged against relate-core's
//! [`static_input_signature`] table: the front battery's env-less pass
//! (the literal half, [`super::static_calls`]) and this module's scoped
//! pass both call it, the former with no bindings and no parameters, the
//! latter with the clause-ordered ones — the LABS-709 `dynamic` module's
//! shape. The battery runs first, so a literal rejection it already made
//! never re-fires here; everything this pass adds is a verdict the
//! env-less half could not reach.
//!
//! The scope model is not this module's: [`ArgTypeVisit`] supplies the
//! argument-kind payload to the one scope-ordered clause walk
//! (`scope::expr_scope::walk_scope_ordered` — which names are in scope at
//! each clause, every nested-body seed), the pattern positions' kinds
//! come from the canonical pattern walk's argument-kind fold
//! (`scope::pattern_usage::bind_clause_arg_kinds`), and the
//! literal-kind correspondence is relate-core's
//! (`StaticArgKind::literal_kind`). Deliberate under-approximations,
//! answered per row instead of at compile time (live refuses them during
//! semantic analysis): a quantifier's or comprehension's bound element,
//! and the union-reducing expressions (`coalesce`, `CASE`) relate-core's
//! module header records.
//!
//! The plan-cache half of the same rule lives in the planner's hit veto
//! (`relate-planner/src/hit_veto.rs`): a cached template's placeholders
//! and a caller's parameters are values, so
//! [`validate_scoped_static_arguments`] runs per original compile and the
//! veto re-derives the verdict on a hit.

use std::collections::BTreeMap;

use relate_core::{StaticArgKind, Value};
use relate_error::{EngineError, ErrorKind};
use relate_names::SmallName;
use relate_parser::{Clause, Expr, LiteralValue, ReturnItem, Statement};

use crate::ast::naming::effective_expr;
use crate::ast::tree::{unparen, walk_expr};
use crate::ident_hash::{IdentHashMap, IdentHashSet};

use super::scope::pattern_usage::bind_clause_arg_kinds;
use super::scope::walk_scope_ordered;
use super::scope::ScopeOrderedVisit;
use super::static_literal::static_type_in;

/// The scope-ordered pass's payload visitor: the statement's bound
/// parameters (the caller's own plus the plan cache's `$__AUTO_*__`
/// placeholders — a placeholder resolves through
/// [`relate_core::auto_literal`], a caller's parameter through the map)
/// and the argument-kind answers each binding shape's payload reads.
/// The battery's env-less half passes the empty map — no bindings, no
/// parameters, only what the argument's own text decides.
struct ArgTypeVisit<'a> {
    params: &'a BTreeMap<String, Value>,
}

impl<'a> ScopeOrderedVisit<StaticArgKind> for ArgTypeVisit<'a> {
    fn item_payload(
        &self,
        item: &ReturnItem,
        incoming: &IdentHashMap<SmallName, StaticArgKind>,
    ) -> Option<StaticArgKind> {
        // The empty shadow set: a projection item is a clause position,
        // not an expression-local binder's body.
        resolve_arg(
            effective_expr(item),
            incoming,
            self.params,
            &IdentHashSet::default(),
        )
        .map(|resolved| resolved.kind)
    }

    fn unwind_payload(
        &self,
        source: &Expr,
        bindings: &IdentHashMap<SmallName, StaticArgKind>,
    ) -> Option<StaticArgKind> {
        // An UNWIND/FOR source's element kind: a list whose elements are
        // uniformly one statically-known kind binds the alias to that
        // kind (live: `UNWIND [1, 2] AS x` makes `x` an Integer); a
        // caller parameter's list carries no element type, so the alias
        // stays undecided (live answers `UNWIND $l AS x` per row). The
        // empty shadow set — the source is a clause position.
        match resolve_arg(source, bindings, self.params, &IdentHashSet::default())?.kind {
            StaticArgKind::List(Some(element)) => Some(*element),
            _ => None,
        }
    }

    fn pattern_payloads(
        &self,
        clause: &Clause,
    ) -> Result<Vec<(SmallName, StaticArgKind)>, EngineError> {
        // The canonical pattern walk's argument-kind fold — the same one
        // walk that answers the scope vocabulary's `VarType`s, with this
        // module's richer payload beside it. The fold's one error is the
        // nested-quantified-path structural rejection a hand-built AST
        // can carry (the parser refuses the shape, and through the
        // engine the scope pass rejects it before this pass runs): it
        // propagates as the typed error that pass raises for the same
        // shape — never a panic, and no static pin is fabricated for a
        // pattern the canonical walk could not walk.
        let mut kinds = IdentHashMap::default();
        bind_clause_arg_kinds(clause, &mut kinds)?;
        Ok(kinds.into_iter().collect())
    }

    fn check_expr(
        &self,
        expr: &Expr,
        bindings: &IdentHashMap<SmallName, StaticArgKind>,
    ) -> Result<(), EngineError> {
        check_expr_tree(expr, bindings, self.params)
    }
}

/// One resolved argument: its statically-known kind, and the caller
/// parameter it *is* when it is one — live's sentence for a parameter
/// argument names the parameter (`Type mismatch for parameter 'p': …`),
/// while a parameter's value reaching the call through a variable keeps
/// the plain sentence.
struct ResolvedArg {
    kind: StaticArgKind,
    parameter: Option<String>,
}

impl ResolvedArg {
    fn of(kind: StaticArgKind) -> Self {
        Self {
            kind,
            parameter: None,
        }
    }
}

/// The one per-call rule over relate-core's static input table: every
/// argument position the signature judges, left to right, against the
/// argument's statically-known kind. A wrong count is the arity rule's
/// (live reports it first), an undecided kind is the runtime's, and the
/// rejection is live's sentence under the `InvalidArgumentType` class —
/// the parameter form when the argument itself is a caller parameter.
/// The bindings are the scope the surrounding clause walk holds (empty
/// for the battery's env-less half); `params` the statement's bound
/// parameters; `shadowed` the expression-local binder names — a
/// quantifier's, comprehension's, reduce's or pattern comprehension's
/// own variable shadows every clause-scope binding of the same name
/// inside its body, so a reference to one is undecided (the bound
/// element's kind is the module's documented gap), never the outer
/// binding.
pub(super) fn check_static_input_call(
    name: &str,
    args: &[Expr],
    bindings: &IdentHashMap<SmallName, StaticArgKind>,
    params: &BTreeMap<String, Value>,
    shadowed: &IdentHashSet<SmallName>,
) -> Result<(), EngineError> {
    let Some(signature) = relate_core::static_input_signature(name) else {
        return Ok(());
    };
    if !signature.judges_count(args.len()) {
        return Ok(());
    }
    for (position, arg) in args.iter().enumerate() {
        let Some(resolved) = resolve_arg(arg, bindings, params, shadowed) else {
            continue;
        };
        if let Some(expected) =
            relate_core::static_input_rejection(signature, position, &resolved.kind)
        {
            let subject = match &resolved.parameter {
                Some(parameter) => format!("Type mismatch for parameter '{parameter}': "),
                None => "Type mismatch: ".to_string(),
            };
            return Err(EngineError::semantic(
                ErrorKind::InvalidArgumentType,
                format!(
                    "{subject}expected {expected} but was {}",
                    resolved.kind.camel_name()
                ),
            ));
        }
    }
    Ok(())
}

/// One name's clause-scope payload under the binder shadow set — the
/// one variable read both a direct reference and the operator
/// lattice's operand resolution follow: a binder-shadowed name is
/// undecided (the bound element's kind is the module's documented
/// gap), never the clause-scope twin it shadows.
fn clause_scope_kind<'a>(
    name: &SmallName,
    bindings: &'a IdentHashMap<SmallName, StaticArgKind>,
    shadowed: &IdentHashSet<SmallName>,
) -> Option<&'a StaticArgKind> {
    if shadowed.contains(name) {
        None
    } else {
        bindings.get(name)
    }
}

/// The statically-known kind of one argument, resolved through the
/// bindings and parameters: literals (a list decorated with its uniform
/// element kind), plan-cache placeholders, caller parameters, variables,
/// the calls whose declared return the core table knows, `count(*)`, and
/// — through the shared operator lattice, projected by the one literal
/// correspondence — a constant expression over any of those. `None` is
/// the runtime's to answer.
fn resolve_arg(
    expr: &Expr,
    bindings: &IdentHashMap<SmallName, StaticArgKind>,
    params: &BTreeMap<String, Value>,
    shadowed: &IdentHashSet<SmallName>,
) -> Option<ResolvedArg> {
    match unparen(expr) {
        Expr::Literal(LiteralValue::Null) => Some(ResolvedArg::of(StaticArgKind::Null)),
        Expr::Literal(LiteralValue::Bool(_)) => Some(ResolvedArg::of(StaticArgKind::Boolean)),
        Expr::Literal(LiteralValue::Integer(_)) => Some(ResolvedArg::of(StaticArgKind::Integer)),
        Expr::Literal(LiteralValue::Float(_)) => Some(ResolvedArg::of(StaticArgKind::Float)),
        Expr::Literal(LiteralValue::String(_)) => Some(ResolvedArg::of(StaticArgKind::String)),
        Expr::List(items) => {
            // The one uniform-element fold (relate-core's), over this
            // pass's per-item resolutions: uniformly one decided kind
            // decorates the list, everything else leaves `List<T>`.
            let element = StaticArgKind::uniform_element(items.iter().map(|item| {
                resolve_arg(item, bindings, params, shadowed).map(|resolved| resolved.kind)
            }));
            Some(ResolvedArg::of(StaticArgKind::List(element)))
        }
        Expr::Map(_) => Some(ResolvedArg::of(StaticArgKind::Map)),
        // A plan-cache placeholder stands for the literal it replaced
        // (ADR-0503): its value's kind, the plain sentence. Any other
        // name is a caller's parameter: its value's kind under the
        // parameter typing — no static kind for a byte array (live
        // answers it per row), elements dropped for a list, a map the
        // reference's union — the sentence naming it.
        Expr::Parameter(name) => match relate_core::auto_literal(name) {
            Some(value) => Some(ResolvedArg::of(StaticArgKind::of_literal_value(&value))),
            None => params.get(name.as_str()).and_then(|value| {
                StaticArgKind::of_param_value(value).map(|kind| ResolvedArg {
                    kind,
                    parameter: Some(name.clone()),
                })
            }),
        },
        // A reference to an expression-local binder's variable reads the
        // bound element — the module's documented gap — never the
        // clause-scope binding of the same name it shadows (the
        // MiscAcceptance path-shadowing shape: `ALL(p IN nodes(p) WHERE
        // …)` with an outer path `p`), through the one clause-scope
        // lookup the operator lattice's operand resolution follows too.
        Expr::Variable(name) => {
            clause_scope_kind(name, bindings, shadowed).map(|kind| ResolvedArg::of(kind.clone()))
        }
        Expr::FunctionCall(call) => {
            let name = call.name.with_str(str::to_ascii_lowercase);
            relate_core::static_call_return(&name).map(ResolvedArg::of)
        }
        Expr::CountStar => Some(ResolvedArg::of(StaticArgKind::Integer)),
        // The operator lattice over the same bindings, through the same
        // clause-scope lookup: a decided constant expression keeps its
        // type (`toUpper(x + 1)` with an integer `x`), a shadowed binder
        // name inside one is undecided like a direct reference (live
        // 2026.10.1 answers `toUpper(p + p)` over a String quantifier
        // element — the outer Integer `p` never reaches the fold), and
        // everything else defers.
        Expr::Unary(_) | Expr::Binary(_) | Expr::Comparison(_) => {
            let literal = static_type_in(expr, &|name: &SmallName| {
                clause_scope_kind(name, bindings, shadowed).and_then(StaticArgKind::literal_kind)
            })?;
            Some(ResolvedArg::of(StaticArgKind::from(literal)))
        }
        _ => None,
    }
}

/// The scope-ordered pass: [`check_static_input_call`] over every
/// expression of every clause, against the bindings the one scope-ordered
/// clause walk holds at that point. Scope-sensitive, so it runs per
/// top-level statement body — the [`super::dynamic`] module's entry
/// shape.
pub(super) fn validate_scoped_static_arguments(
    stmt: &Statement,
    params: &BTreeMap<String, Value>,
) -> Result<(), EngineError> {
    let visit = ArgTypeVisit { params };
    let mut bindings = IdentHashMap::default();
    walk_scope_ordered(stmt, &mut bindings, &visit)
}

/// Every expression node of one root: the typed-builtin calls are judged
/// against the bindings the surrounding clause walk carries, with the
/// root's expression-local binder names shadowing their clause-scope
/// twins inside their bodies.
fn check_expr_tree(
    expr: &Expr,
    bindings: &IdentHashMap<SmallName, StaticArgKind>,
    params: &BTreeMap<String, Value>,
) -> Result<(), EngineError> {
    let shadowed = binder_names(expr);
    walk_expr(expr, &mut |expr| {
        if let Expr::FunctionCall(call) = expr {
            let name = call.name.with_str(str::to_ascii_lowercase);
            check_static_input_call(&name, &call.args, bindings, params, &shadowed)?;
        }
        Ok(())
    })
}

/// The expression-local binder names of one root — the variables a
/// quantifier, list comprehension, `reduce`/`allReduce` or pattern
/// comprehension binds inside it. A reference to one inside the
/// binder's body reads the bound element, not any clause-scope binding
/// of the same name, so the scoped pass treats it as undecided — the
/// shadowing rule that keeps the quantifier gap (the module header's
/// deliberate under-approximation) from becoming an over-rejection.
/// The set is collected per root (a name a sibling position still
/// references outside the binder's body loses its rejection there too —
/// the same under-approximation, the safe direction).
fn binder_names(expr: &Expr) -> IdentHashSet<SmallName> {
    let mut names = IdentHashSet::default();
    // The walk's only failure is the depth cap, which the battery's own
    // guard already refused — the collected names stand.
    let _ = walk_expr(expr, &mut |expr| {
        match expr {
            Expr::Quantifier(q) => {
                names.insert(q.variable.clone());
            }
            Expr::ListComprehension(c) => {
                names.insert(c.variable.clone());
            }
            Expr::Reduce(reduce) => {
                names.insert(reduce.accumulator.clone());
                names.insert(reduce.variable.clone());
            }
            Expr::AllReduce(r) => {
                names.insert(r.accumulator.clone());
                names.insert(r.variable.clone());
            }
            Expr::PatternComprehension(pc) => {
                if let Some(name) = &pc.path_variable {
                    names.insert(name.clone());
                }
                for name in crate::ast::collect::pattern_vars(std::slice::from_ref(&pc.pattern)) {
                    names.insert(name.clone());
                }
            }
            _ => {}
        }
        Ok(())
    });
    names
}
#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::BTreeMap;

    fn check(query: &str, params: &BTreeMap<String, Value>) -> Result<(), EngineError> {
        let stmt = relate_parser::parse(query).expect("parse");
        validate_scoped_static_arguments(&stmt, params)
    }

    fn rejection(query: &str, params: &BTreeMap<String, Value>) -> String {
        let error =
            check(query, params).expect_err(&format!("`{query}` must be rejected at compile time"));
        assert_eq!(error.kind(), ErrorKind::InvalidArgumentType, "{query}");
        error
            .to_string()
            .strip_prefix("InvalidArgumentType: ")
            .expect("the rejection carries the InvalidArgumentType token")
            .to_string()
    }

    fn no_params() -> BTreeMap<String, Value> {
        BTreeMap::new()
    }

    fn params(entries: &[(&str, Value)]) -> BTreeMap<String, Value> {
        entries
            .iter()
            .map(|(name, value)| (name.to_string(), value.clone()))
            .collect()
    }

    /// The argument families the live probes verified: each shape the
    /// reference engine refuses during semantic analysis, with its own
    /// sentence — an entity, a variable carrying a statically-known
    /// kind, a call's declared return, and a bound parameter.
    #[test]
    fn the_live_verified_argument_shapes_reject_with_lives_sentences() {
        for (query, sentence) in [
            // Entities: pattern-bound, and through a WITH alias.
            (
                "MATCH p=(a:L1)-[r:T1]->(b:L2) RETURN toUpper(r) AS v",
                "Type mismatch: expected String but was Relationship",
            ),
            (
                "MATCH p=(a:L1)-[r:T1]->(b:L2) RETURN LOWER(p) AS v",
                "Type mismatch: expected String but was Path",
            ),
            (
                "MATCH (a:L1) RETURN toUpper(a) AS v",
                "Type mismatch: expected String but was Node",
            ),
            (
                "MATCH (a:L1) WITH a AS w RETURN toUpper(w) AS v",
                "Type mismatch: expected String but was Node",
            ),
            (
                "MATCH ()-[r:T1]->() RETURN labels(r) AS v",
                "Type mismatch: expected Node but was Relationship",
            ),
            (
                "MATCH (a:L1) RETURN nodes(a) AS v",
                "Type mismatch: expected Path but was Node",
            ),
            (
                "MATCH (a:L1) RETURN size(a) AS v",
                "Type mismatch: expected String, Vector or List<T> but was Node",
            ),
            (
                "MATCH (a:L1) RETURN split(a, ',') AS v",
                "Type mismatch: expected String but was Node",
            ),
            (
                "MATCH (a:L1) RETURN left(a, 1) AS v",
                "Type mismatch: expected String but was Node",
            ),
            (
                "MATCH (a:L1) RETURN abs(a) AS v",
                "Type mismatch: expected Float or Integer but was Node",
            ),
            (
                "MATCH (a:L1) RETURN startNode(a) AS v",
                "Type mismatch: expected Relationship but was Node",
            ),
            // A variable-length relationship's variable is the list it
            // matched (live 2026.10.1: `… but was List<Relationship>`);
            // `size`/`head` over it admit (the runtime green rows below).
            (
                "MATCH ()-[r*1..2]->() RETURN labels(r) AS v",
                "Type mismatch: expected Node but was List<Relationship>",
            ),
            (
                "MATCH ()-[r*1..2]->() RETURN toUpper(r) AS v",
                "Type mismatch: expected String but was List<Relationship>",
            ),
            // Variables carrying statically-known kinds: the projections,
            // the arithmetic over them, an UNWIND/FOR element, a subquery
            // export.
            (
                "WITH 1 AS x RETURN toUpper(x) AS v",
                "Type mismatch: expected String but was Integer",
            ),
            (
                "WITH 1 AS x WITH x AS y RETURN toUpper(y) AS v",
                "Type mismatch: expected String but was Integer",
            ),
            (
                "WITH 1 AS x RETURN toUpper(x + 1) AS v",
                "Type mismatch: expected String but was Integer",
            ),
            (
                "WITH [1] AS x RETURN toUpper(x) AS v",
                "Type mismatch: expected String but was List<Integer>",
            ),
            (
                "WITH {a: 1} AS x RETURN toUpper(x) AS v",
                "Type mismatch: expected String but was Map",
            ),
            (
                "UNWIND [1, 2] AS x RETURN toUpper(x) AS v",
                "Type mismatch: expected String but was Integer",
            ),
            // A variable source through a fresh alias: the source reads
            // the clause's input (live 2026.10.1, probe 2026-12-04: the
            // element kind carries).
            (
                "WITH [1] AS x UNWIND x AS y RETURN toUpper(y) AS v",
                "Type mismatch: expected String but was Integer",
            ),
            (
                "FOR t IN [true] RETURN toUpper(t) AS v",
                "Type mismatch: expected String but was Boolean",
            ),
            (
                "CALL { RETURN 1 AS x } RETURN toUpper(x) AS v",
                "Type mismatch: expected String but was Integer",
            ),
            (
                "WITH 1 AS x RETURN size(x) AS v",
                "Type mismatch: expected String, Vector or List<T> but was Integer",
            ),
            (
                "WITH 'a' AS x RETURN abs(x) AS v",
                "Type mismatch: expected Float or Integer but was String",
            ),
            (
                "WITH 1 AS x RETURN head(x) AS v",
                "Type mismatch: expected List<T> but was Integer",
            ),
            // A call's declared return type.
            (
                "RETURN toUpper(date()) AS v",
                "Type mismatch: expected String but was Date",
            ),
            (
                "RETURN toUpper(duration('P1D')) AS v",
                "Type mismatch: expected String but was Duration",
            ),
            (
                "RETURN toUpper(date('2020-01-01')) AS v",
                "Type mismatch: expected String but was Date",
            ),
            (
                "RETURN toUpper(e()) AS v",
                "Type mismatch: expected String but was Float",
            ),
            (
                "RETURN abs(toString(1)) AS v",
                "Type mismatch: expected Float or Integer but was String",
            ),
            (
                "RETURN toUpper(char_length('a')) AS v",
                "Type mismatch: expected String but was Integer",
            ),
            (
                "MATCH (n:L1) RETURN toUpper(labels(n)) AS v",
                "Type mismatch: expected String but was List<String>",
            ),
            (
                "RETURN substring('abcdef', date('2020-01-01')) AS v",
                "Type mismatch: expected Integer but was Date",
            ),
            (
                "RETURN toInteger(date()) AS v",
                "Type mismatch: expected Boolean, Float, Integer or String but was Date",
            ),
            (
                "RETURN toInteger({a: 1}) AS v",
                "Type mismatch: expected Boolean, Float, Integer or String but was Map",
            ),
            (
                "RETURN toBoolean(date()) AS v",
                "Type mismatch: expected Boolean, Integer or String but was Date",
            ),
            (
                "WITH date() AS x RETURN toUpper(x) AS v",
                "Type mismatch: expected String but was Date",
            ),
        ] {
            assert_eq!(rejection(query, &no_params()), sentence, "{query}");
        }
    }

    /// The parameter family: a caller's parameter value is a compile-time
    /// constant, and live's sentence names the parameter itself — the
    /// union rendering for a map, `List<T>` for a list — while a
    /// parameter's value reaching the call through a variable keeps the
    /// plain sentence.
    #[test]
    fn bound_parameters_reject_with_the_parameter_sentence() {
        for (query, bound, sentence) in [
            (
                "RETURN toUpper($p) AS v",
                params(&[("p", Value::Int(1))]),
                "Type mismatch for parameter 'p': expected String but was Integer",
            ),
            (
                "RETURN toUpper($p) AS v",
                params(&[("p", Value::Bool(true))]),
                "Type mismatch for parameter 'p': expected String but was Boolean",
            ),
            (
                "RETURN toUpper($p) AS v",
                params(&[("p", Value::List(vec![Value::Int(1)].into()))]),
                "Type mismatch for parameter 'p': expected String but was List<T>",
            ),
            (
                "RETURN toUpper($p) AS v",
                params(&[("p", Value::Map(Default::default()))]),
                "Type mismatch for parameter 'p': expected String but was Map, Node or Relationship",
            ),
            (
                "RETURN abs($p) AS v",
                params(&[("p", Value::String("a".into()))]),
                "Type mismatch for parameter 'p': expected Float or Integer but was String",
            ),
            (
                "RETURN head($p) AS v",
                params(&[("p", Value::String("a".into()))]),
                "Type mismatch for parameter 'p': expected List<T> but was String",
            ),
            (
                "RETURN labels($p) AS v",
                params(&[("p", Value::Int(1))]),
                "Type mismatch for parameter 'p': expected Node but was Integer",
            ),
            (
                "RETURN left($s, $n) AS v",
                params(&[("s", Value::String("a".into())), ("n", Value::String("b".into()))]),
                "Type mismatch for parameter 'n': expected Integer but was String",
            ),
            // A parameter's value through a variable: the plain sentence.
            (
                "WITH $p AS x RETURN toUpper(x) AS v",
                params(&[("p", Value::Int(1))]),
                "Type mismatch: expected String but was Integer",
            ),
            // An UNWIND source whose items are the caller's parameters
            // decorates through the uniform element fold: the alias
            // carries the element kind (the cold twin of the veto's
            // pin).
            (
                "UNWIND [$p] AS x RETURN toUpper(x) AS v",
                params(&[("p", Value::Int(1))]),
                "Type mismatch: expected String but was Integer",
            ),
            // A list argument's element kind is value-decided the same
            // way: `[$p]` decorates as the parameter's kind.
            (
                "RETURN split('', [$p]) AS v",
                params(&[("p", Value::Int(1))]),
                "Type mismatch: expected String or List<String> but was List<Integer>",
            ),
            // A WHEN predicate reads its position through the canonical
            // root enumeration like every other expression root — a
            // bound parameter there is a compile-time constant too (a
            // standalone conditional is the whole statement, so the
            // predicate is the one position the env-less battery cannot
            // reach with a caller parameter).
            (
                "WHEN toUpper($p) = 'A' THEN RETURN 1 ELSE RETURN 2",
                params(&[("p", Value::Int(1))]),
                "Type mismatch for parameter 'p': expected String but was Integer",
            ),
        ] {
            assert_eq!(rejection(query, &bound), sentence, "{query}");
        }
    }

    /// What stays green, each shape live-verified: the arguments a row
    #[test]
    fn the_runtime_decided_and_admitted_shapes_stay_green() {
        for (query, bound) in [
            ("MATCH (n) RETURN toUpper(n.name) AS v", no_params()),
            ("WITH n.name AS v RETURN toUpper(v) AS v", no_params()),
            ("UNWIND [1, 'a'] AS x RETURN toUpper(x) AS v", no_params()),
            // A heterogeneous element list through a fresh alias: the
            // source's element kinds are mixed, so the alias is
            // undecided (live 2026.10.1, probe 2026-12-04: runtime
            // TypeError).
            (
                "WITH [1, 'a'] AS x UNWIND x AS y RETURN toUpper(y) AS v",
                no_params(),
            ),
            ("UNWIND [1, null] AS x RETURN toUpper(x) AS v", no_params()),
            ("UNWIND null AS x RETURN toUpper(x) AS v", no_params()),
            ("WITH null AS x RETURN toUpper(x) AS v", no_params()),
            (
                "UNWIND $l AS x RETURN toUpper(x) AS v",
                params(&[("l", Value::List(vec![Value::Int(1)].into()))]),
            ),
            // A byte-array parameter carries no static kind (live 2026.10.1
            // answers `toUpper($p)` with a bytes value only at runtime,
            // `size($p)`/`head($p)` answering).
            (
                "RETURN toUpper($p) AS v",
                params(&[("p", Value::Bytes(vec![1u8].into()))]),
            ),
            (
                "RETURN size($p) AS v",
                params(&[("p", Value::Bytes(vec![1u8, 2u8].into()))]),
            ),
            (
                "RETURN head($p) AS v",
                params(&[("p", Value::Bytes(vec![1u8, 2u8].into()))]),
            ),
            ("RETURN toUpper(coalesce(1, 2)) AS v", no_params()),
            ("RETURN toUpper(head([1])) AS v", no_params()),
            ("RETURN toUpper(collect(1)) AS v", no_params()),
            ("RETURN toUpper(timestamp()) AS v", no_params()),
            ("RETURN reverse(1) AS v", no_params()),
            ("RETURN toInteger([1]) AS v", no_params()),
            ("RETURN toBoolean([1]) AS v", no_params()),
            ("RETURN toInteger(true) AS v", no_params()),
            ("RETURN toBoolean(1) AS v", no_params()),
            ("RETURN sqrt(4) AS v", no_params()),
            ("RETURN ceil(1) AS v", no_params()),
            ("RETURN split('a', ['a', 'b']) AS v", no_params()),
            // A uniform-null delimiter list defers — null propagates and
            // the empty-input branch fires before the separator list is
            // decoded (live 2026.10.1, probe 2026-12-04: null, `['']`).
            ("RETURN split('a', [null]) AS v", no_params()),
            ("RETURN split('', [null]) AS v", no_params()),
            ("RETURN split('a', [null, null]) AS v", no_params()),
            ("RETURN head([1]) AS v", no_params()),
            ("RETURN size([1]) AS v", no_params()),
            ("RETURN isEmpty([1]) AS v", no_params()),
            ("MATCH (n) RETURN isEmpty(n) AS v", no_params()),
            ("RETURN toUpper('a') AS v", no_params()),
            ("RETURN toUpper(toString(1)) AS v", no_params()),
            // A variable-length relationship's list admits where a list
            // does, and its element is a relationship.
            ("MATCH ()-[r*1..2]->() RETURN size(r) AS v", no_params()),
            ("MATCH ()-[r*1..2]->() RETURN head(r) AS v", no_params()),
            // A quantified path pattern's group variables stay undecided.
            (
                "MATCH ((a)-[:T1]->(b)){1,2} RETURN size(a) AS v",
                no_params(),
            ),
            ("RETURN abs($p) AS v", params(&[("p", Value::Int(1))])),
            (
                "RETURN toUpper($p) AS v",
                params(&[("p", Value::String("a".into()))]),
            ),
            (
                "RETURN head($p) AS v",
                params(&[("p", Value::List(vec![Value::Int(1)].into()))]),
            ),
            // A parameter map admits where a member admits (labels keeps
            // the runtime decision), and a heterogeneously-elemented list
            // defers to the runtime.
            (
                "RETURN labels($p) AS v",
                params(&[("p", Value::Map(Default::default()))]),
            ),
            ("RETURN split('a', [1, 'a']) AS v", no_params()),
            // The arity rule owns every count outside the table's bounds.
            ("RETURN toUpper(1, 2) AS v", no_params()),
            ("RETURN bTrim(1, 2, 3) AS v", no_params()),
            ("RETURN left(1) AS v", no_params()),
            // The battery's own pins keep their verdicts through this
            // pass: an undecided variable, an unbound parameter.
            ("WITH n AS x RETURN toUpper(x) AS v", no_params()),
            ("RETURN toUpper($p) AS v", no_params()),
        ] {
            check(query, &bound)
                .unwrap_or_else(|error| panic!("`{query}` must stay green: {error}"));
        }
    }

    /// An expression-local binder's variable shadows its clause-scope
    /// twin inside the binder's body: the reference reads the bound
    /// element (the module's documented gap), never the outer binding —
    /// the MiscAcceptance path-shadowing shape, which the pass must not
    /// over-reject (probed through the harness corpus as a regression).
    #[test]
    fn an_expression_local_binder_shadows_its_clause_scope_twin() {
        for query in [
            &[
                "MATCH p = (a:L1)-[r:T1]->(b:L2)",
                "WHERE ALL(p IN nodes(p) WHERE size(labels(p)) > 0)",
                "RETURN nodes(p) AS v",
            ]
            .join(" "),
            "WITH [1] AS x RETURN any(x IN ['a'] WHERE toUpper(x) = 'A') AS v",
            "WITH 1 AS x RETURN [y IN ['a'] | toUpper(y)] AS v",
        ] {
            check(query, &no_params())
                .unwrap_or_else(|error| panic!("`{query}` must stay green: {error}"));
        }
    }

    /// The operator lattice's operand resolution follows the same
    /// binder-shadow rule as a direct reference (live 2026.10.1,
    /// probed 2026-12-04): a shadowed name inside an arithmetic
    /// operand is undecided, so `toUpper(p + p)` over a String binder
    /// element compiles and the runtime answers the element's own
    /// arithmetic — live returns `true` / `['AA']`, and the outer
    /// Integer `p` never reaches the fold. The genuine clause-scope
    /// Integer through the same fold keeps its compile-time rejection
    /// (the `toUpper(x + 1)` row in the family tables above).
    #[test]
    fn the_operator_lattice_operand_resolution_follows_the_shadow_rule() {
        for query in [
            "WITH 1 AS p RETURN any(p IN ['a'] WHERE toUpper(p + p) = 'AA') AS v",
            "WITH 1 AS q RETURN [q IN ['a'] | toUpper(q + q)] AS v",
            "WITH 1 AS p RETURN any(p IN ['a'] WHERE size(p + p) = 2) AS v",
        ] {
            check(query, &no_params())
                .unwrap_or_else(|error| panic!("`{query}` must stay green: {error}"));
        }
    }

    /// The scoped pass walks every arm of a conditional, the sibling
    /// dynamic pass's shape: a write-only arm (a `BranchShape::Omitted`
    /// body — `conditional_output_columns` yields nothing) still walks
    /// its own scope, and so does every arm after it — a scoped
    /// rejection inside any of them fires — while the arms' export
    /// agreement stays a separate concern: a non-tabular arm ends the
    /// export binding, never the walk.
    #[test]
    fn a_conditional_walks_every_arm_even_a_non_tabular_one() {
        let refused = params(&[("p", Value::Int(1)), ("q", Value::Int(1))]);
        // The write-only WHEN arm's own body: its typed call still fires.
        rejection(
            "WHEN true THEN MATCH (n:Nope) SET n.x = toUpper($p) \
             ELSE MATCH (m:Nope) SET m.y = lower($q)",
            &refused,
        );
        // The ELSE arm after the non-tabular WHEN arm: walked too.
        rejection(
            "WHEN true THEN MATCH (n:Nope) SET n.x = 1 \
             ELSE MATCH (m:Nope) SET m.y = lower($q)",
            &refused,
        );
        // The tabular conditional keeps its every-arm check (the control).
        rejection(
            "WHEN true THEN MATCH (n:Nope) RETURN toUpper($p) AS v \
             ELSE RETURN lower($q) AS w",
            &refused,
        );
        // And the admitted values keep the statements green.
        let admitted = params(&[
            ("p", Value::String("a".into())),
            ("q", Value::String("b".into())),
        ]);
        for query in [
            "WHEN true THEN MATCH (n:Nope) SET n.x = toUpper($p) \
             ELSE MATCH (m:Nope) SET m.y = lower($q)",
            "WHEN true THEN MATCH (n:Nope) RETURN toUpper($p) AS v \
             ELSE RETURN lower($q) AS w",
        ] {
            check(query, &admitted)
                .unwrap_or_else(|error| panic!("`{query}` must stay green: {error}"));
        }
    }

    /// A hand-built AST can carry a nested quantified path pattern (the
    /// parser refuses the shape, so no parsed statement reaches it):
    /// driving this pass directly answers the canonical pattern walk's
    /// typed structural rejection — the same `NestedQuantification`
    /// error the scope pass raises for the same shape — never a panic
    /// (the LABS-70 contract the sibling pass pins; through the engine
    /// the scope pass rejects the statement before this pass runs). The
    /// statement is the shared LABS-70 fixture
    /// (`scope::pattern_usage::nested_quantified_path_statement`), so
    /// the two pins cannot drift apart.
    #[test]
    fn a_hand_built_nested_quantified_path_is_a_typed_error_not_a_panic() {
        let stmt = super::super::scope::pattern_usage::nested_quantified_path_statement();
        let error = validate_scoped_static_arguments(&stmt, &no_params())
            .expect_err("the hand-built nested-QPP statement must be rejected");
        assert!(
            error.to_string().contains("NestedQuantification"),
            "wrong error: {error}"
        );
    }
}
