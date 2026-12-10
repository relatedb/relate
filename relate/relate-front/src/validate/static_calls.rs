//! The front-end static argument checks for builtin calls: the literal
//! argument types and value domains the statement text decides (`vector()`
//! construction and similarity, the statically-typed input table's
//! literal half, `nullif()`/`format()` arity, `replace()`'s limit, the
//! temporal constructors' `(value, pattern)` form, quantifier/`allReduce()`
//! list operands, path-selector counts, and `IN TRANSACTIONS` concurrency).
//!
//! The statically-typed input table itself is judged by the one per-call
//! rule ([`super::static_args::check_static_input_call`]): this module's
//! battery pass calls it with the unbound environment — the literal (and
//! plan-cache placeholder) half — and the clause-ordered scoped pass
//! (`super::static_args`) adds the bindings-and-parameters half around
//! it. Both halves' rejections are compile-time `SyntaxError`s.
//!
//! Neo4j performs these during semantic analysis and reports them as
//! compile-time `SyntaxError`s: a literal of the wrong type — or a literal
//! value outside its domain — is a front-end rejection, never a row-time
//! failure. The executor keeps its runtime backstop for arguments whose type
//! is only known per row (a property read, a `CASE` result), so the two
//! classes split on "statically knowable", exactly as live Neo4j splits
//! them. Every rejection here rides the front-end boundary, which reports the
//! SyntaxError class.

use relate_core::{
    builtin_arity, is_valid_path_construct_arity, map_entity_mismatch_detail, LiteralValueKind,
    PreviewFeatures, Value, PATH_CONSTRUCT_ARITY,
};
use relate_error::{EngineError, ErrorKind};
use relate_model::HasSpan;
use relate_model::VectorCoordToken;
use relate_parser::{
    Clause, Concurrency, Expr, ExprKind, FunctionCallExpr, PathCount, PathSelector,
};
use std::collections::BTreeMap;

use crate::ast::stmt_ref::StmtRef;
use crate::ast::tree::{
    unparen, walk_clause_list_tree_with_clauses, walk_value_def_exprs, SubqueryDescent,
};

use super::boolean_position::boolean_operand_check;
use super::static_arithmetic::expr_is_bare_var;
use super::static_literal::{
    at_node, non_numeric_leaf_class, reject_temporal_operand, require_integer_argument,
    require_list_operand, require_static_type, static_int_value, static_literal_type,
    static_string_value, string_type_mismatch, INTEGER_ONLY, INTEGER_OR_NULL, LIST_OR_NULL,
    MAP_OR_NULL, STRING_OR_NULL,
};

/// Apply this module's static argument checks to one statement node: the
/// VALUE-definition binding expressions and the node's clauses — the
/// pairing the per-statement battery reads once, here, never as two
/// call-site halves whose order is policy the battery owns.
pub fn validate_static_call_types(
    stmt: StmtRef<'_>,
    preview: PreviewFeatures,
) -> Result<(), EngineError> {
    // The VALUE-definition expressions first (the historical battery
    // order): the node's span is the position of a call rule that names
    // no operand (ADR-0800), the same contract the clause walk keeps.
    walk_value_def_exprs(stmt.all_value_defs(), &mut |e| {
        at_node(e, check_static_call(e, preview))
    })?;
    // Every expression of this node's clause shapes (the page stages
    // included) and the two clause-shaped checks (path selectors, `IN
    // TRANSACTIONS` concurrency) — one walk, one traversal. Nested
    // statement bodies are opaque here: the validation battery already
    // visits each as its own node, so entering them would re-check every
    // body once per ancestor.
    walk_clause_list_tree_with_clauses(
        stmt.clauses(),
        SubqueryDescent::Opaque,
        // The node's span is the position of a call rule that names no
        // operand (ADR-0800).
        &mut |e| at_node(e, check_static_call(e, preview)),
        &mut check_clause_static_call,
    )
}

/// The clause-shaped static checks — the two decided per clause rather
/// than per expression: a MATCH pattern's path selectors and a subquery
/// call's `IN TRANSACTIONS` concurrency.
fn check_clause_static_call(clause: &Clause) -> Result<(), EngineError> {
    match clause {
        Clause::Match(mc) => {
            for path in &mc.pattern {
                check_path_selector(path.selector.as_ref())
                    .map_err(|error| error.located(path.span()))?;
            }
        }
        Clause::CallSubquery(cs) => {
            if let Some(in_tx) = &cs.in_transactions {
                check_concurrency(&in_tx.concurrency)
                    .map_err(|error| error.located(clause.span()))?;
            }
        }
        // Every other clause shape carries no clause-level static check;
        // its expressions were the expression visitor's.
        _ => {}
    }
    Ok(())
}

/// A path-selector count is a positive integer. The parser rejects a literal
/// zero outright; a plan-cache placeholder (the literal it replaced) and a
/// caller's parameter arrive as `PathCount::Parameter`, and only the
/// placeholder is decidable here.
fn check_path_selector(selector: Option<&PathSelector>) -> Result<(), EngineError> {
    let count = match selector {
        Some(PathSelector::Any(count)) => count.as_ref(),
        Some(PathSelector::Shortest { count, .. }) => count.as_ref(),
        _ => None,
    };
    let Some(PathCount::Parameter(name)) = count else {
        return Ok(());
    };
    match relate_core::auto_literal(name) {
        Some(Value::Int(value)) if value > 0 => Ok(()),
        Some(Value::Int(_)) => Err(EngineError::semantic(
            ErrorKind::NegativeIntegerArgument,
            "path selector count must be positive".to_string(),
        )),
        Some(_) => Err(EngineError::semantic(
            ErrorKind::InvalidArgumentType,
            "path selector count must be an integer".to_string(),
        )),
        // A caller's own parameter: the runtime resolves it.
        None => Ok(()),
    }
}

/// The `IN TRANSACTIONS` concurrency value is an integer; a statically-known
/// value of any other type (`IN null CONCURRENT TRANSACTIONS`) is a
/// compile-time type error.
fn check_concurrency(concurrency: &Concurrency) -> Result<(), EngineError> {
    let Concurrency::Value(expr) = concurrency else {
        return Ok(());
    };
    // A null concurrency is rejected here too: the value is an integer.
    require_integer_argument(expr, "concurrency", INTEGER_ONLY)
}

/// The per-node visitor for [`validate_static_call_types`].
fn check_static_call(e: &Expr, preview: PreviewFeatures) -> Result<(), EngineError> {
    match &e.kind {
        ExprKind::FunctionCall(fc) => check_static_function_call(fc),
        ExprKind::Quantifier(q) => require_list_operand(&q.list, "quantifier needs a list"),
        ExprKind::AllReduce(r) => check_all_reduce(r, preview),
        ExprKind::PathConstruct(elements) => check_path_construct_arity(elements),
        _ => Ok(()),
    }
}

/// `PATH [n1, r1, n2, ...]` requires an odd number of at least three elements;
/// the caller attaches the expression span via `at_node`.
fn check_path_construct_arity(elements: &[Expr]) -> Result<(), EngineError> {
    is_valid_path_construct_arity(elements.len())
        .then_some(())
        .ok_or_else(|| EngineError::semantic(ErrorKind::SyntaxError, PATH_CONSTRUCT_ARITY))
}

fn check_static_function_call(fc: &FunctionCallExpr) -> Result<(), EngineError> {
    let name = fc.name.with_str(str::to_ascii_lowercase);
    check_builtin_arity(&name, &fc.args)?;
    // The statically-typed input table's env-less half: the literal the
    // argument itself spells, and the plan-cache placeholder standing for
    // one — no bindings, no parameters (the empty map), no shadowed
    // binder names (the battery holds no scope a binder could shadow).
    // The clause-ordered pass (`static_args`) re-judges every call with
    // the bindings, parameters and shadows around it — the battery runs
    // first, so a rejection here is already the pass's own first error.
    super::static_args::check_static_input_call(
        &name,
        &fc.args,
        &Default::default(),
        &BTreeMap::new(),
        &Default::default(),
    )?;
    match name.as_str() {
        "vector" => check_vector_call(&fc.args),
        "vector.similarity.cosine" | "vector.similarity.euclidean" => {
            check_vector_similarity_call(&fc.args, &name)
        }
        "properties" => check_properties_argument(&fc.args),
        "keys" => check_keys_argument(&fc.args),
        "replace" => check_replace_limit(&fc.args),
        n if relate_core::temporal::is_constructor(n) => check_temporal_call(&fc.args),
        _ => Ok(()),
    }
}

/// `vector.similarity.cosine`/`vector.similarity.euclidean` take two
/// vector-shaped operands. A missing/extra argument is the runtime arity
/// rejection (a dynamic shape, not a type fault), so only the two-argument
/// form is checked here — the slice pattern states that shape once, the
/// same idiom as the sibling checks.
fn check_vector_similarity_call(args: &[Expr], name: &str) -> Result<(), EngineError> {
    let [a, b] = args else {
        return Ok(());
    };
    require_vector_operand(a, name)?;
    require_vector_operand(b, name)
}

/// `properties(x)` requires a node, relationship or map; a statically known
/// literal of another kind is the compile-time rejection (Graph9 5-7).
fn check_properties_argument(args: &[Expr]) -> Result<(), EngineError> {
    check_sole_argument(args, MAP_OR_NULL, |ty| {
        format!(
            "properties() requires a node, relationship, or map, got {}",
            ty.camel_name()
        )
    })
}

/// `keys()` reads the same operand family as `properties()`: a node, a
/// relationship or a map. Live 2026.10.1 rejects a literal of any other
/// kind at compile time (SyntaxError 22G03, `Type mismatch: expected Map,
/// Node or Relationship but was String`); `keys(null)` stays null and a
/// runtime-typed operand stays runtime-decided — the executor's runtime
/// arm refuses that one per row with the same sentence.
fn check_keys_argument(args: &[Expr]) -> Result<(), EngineError> {
    check_sole_argument(args, MAP_OR_NULL, |ty| {
        map_entity_mismatch_detail(ty.camel_name())
    })
}

/// The one single-operand gate the one-argument builtins share — the
/// map-like operand of `properties()` and `keys()`, the statically-typed
/// STRING inputs: only the one-argument shape is judged (every other count
/// defers to the arity rule), statically gated against the caller's
/// `allowed` family, with the caller's authored mismatch `detail`.
fn check_sole_argument(
    args: &[Expr],
    allowed: &[LiteralValueKind],
    detail: impl FnOnce(&LiteralValueKind) -> String,
) -> Result<(), EngineError> {
    let [arg] = args else {
        return Ok(());
    };
    require_static_type(arg, allowed, detail)
}

/// The cross-layer arity contract `relate-core` owns for `name`: a call with
/// the wrong argument count is the compile-phase
/// `InvalidNumberOfArguments` rejection. One table feeds this check and the
/// planner's rule dispatch, so the count and the authored message have one
/// home. Names with an arity contract and no further static argument check
/// (`nullif()`, `format()`) are this contract's alone — the dispatcher's
/// match lists only the names with a check behind them.
fn check_builtin_arity(name: &str, args: &[Expr]) -> Result<(), EngineError> {
    let Some(contract) = builtin_arity(name) else {
        return Ok(());
    };
    match contract.violation(args.len()) {
        // The contract carries the bare detail; the typed channel composes
        // the class token exactly once.
        Some(detail) => Err(EngineError::semantic(
            ErrorKind::InvalidNumberOfArguments,
            detail,
        )),
        None => Ok(()),
    }
}

/// `vector(list, dimension, coordinateType)` — the only supported shape. The
/// three-argument count is the shared arity contract checked before this
/// function; the parser produces the coordinate type as a literal string, so
/// its vocabulary is the other static fact here.
fn check_vector_call(args: &[Expr]) -> Result<(), EngineError> {
    let [list, dimension_arg, coordinate_type]: &[Expr; 3] = args
        .try_into()
        .expect("check_builtin_arity admitted exactly three vector() arguments");
    if let Some(coord) = static_string_value(coordinate_type) {
        if relate_model::VectorCoordKind::from_alias(&coord).is_none() {
            return Err(EngineError::semantic(
                ErrorKind::InvalidArgumentType,
                format!("Invalid vector inner type: {coord}"),
            )
            .located(coordinate_type.span));
        }
    }
    require_integer_argument(dimension_arg, "vector() dimension", INTEGER_OR_NULL)?;
    if let Some(dimension) = static_int_value(dimension_arg) {
        if !relate_model::VECTOR_DIMENSION_RANGE.contains(&dimension) {
            return Err(EngineError::semantic(
                ErrorKind::NumberOutOfRange,
                format!(
                    "vector() dimension must be in the range {}",
                    relate_model::dimension_range_text()
                ),
            )
            .located(dimension_arg.span));
        }
    }
    match static_literal_type(list) {
        Some(LiteralValueKind::String) => {
            if let Some(text) = static_string_value(list) {
                if coordinate_text_is_malformed(&text) {
                    return Err(EngineError::semantic(
                        ErrorKind::InvalidArgumentType,
                        "InvalidVectorCoordinates".to_string(),
                    )
                    .located(list.span));
                }
            }
            Ok(())
        }
        Some(LiteralValueKind::List) => require_numeric_list_elements(list, "vector()"),
        None | Some(LiteralValueKind::Null) => Ok(()),
        Some(ty) => Err(EngineError::semantic(
            ErrorKind::InvalidArgumentType,
            format!("vector() requires a numeric list, got {}", ty.name()),
        )
        .located(list.span)),
    }
}

/// Whether a literal coordinate string is malformed at the *input* level:
/// missing brackets, or a token the shared tokenizer classifies as
/// [`VectorCoordToken::Malformed`]. Live Neo4j reports a non-numeric but
/// valid value token (`foo`, `'x'`, `true`) as a run-time type mismatch
/// (`Neo.ClientError.Statement.TypeError`), while a malformed numeric token
/// (`6 005`) is a compile-time input error.
fn coordinate_text_is_malformed(text: &str) -> bool {
    match relate_model::VectorCoordKind::coordinate_tokens(text) {
        None => true,
        Some(tokens) => tokens
            .iter()
            .any(|token| matches!(token, VectorCoordToken::Malformed)),
    }
}

/// One operand of `vector.similarity.*`: a vector, a list of numbers, or
/// null. A literal list element of any other static type makes the list a
/// compile-time type error.
fn require_vector_operand(arg: &Expr, what: &str) -> Result<(), EngineError> {
    // A no-op for a non-list; a list literal passes the type gate below.
    require_numeric_list_elements(arg, what)?;
    require_static_type(arg, LIST_OR_NULL, |ty| {
        format!(
            "Type mismatch: expected Vector, List<Float>, List<Integer> or \
                 List<Number> but was {}",
            ty.name()
        )
    })?;
    // The temporal-constructor half of the list rule, the shared helper —
    // the vector position's own authored sentence.
    reject_temporal_operand(arg, |_| {
        "Type mismatch: expected Vector, List<Float>, List<Integer> or List<Number> \
         but was a temporal value"
            .to_string()
    })
}

/// Reject a static list literal with an element of a static non-numeric,
/// non-null type (BOOLEAN, STRING, a nested LIST, MAP, …). Unknown element
/// types (a variable, a property read) stay with the runtime.
fn require_numeric_list_elements(expr: &Expr, what: &str) -> Result<(), EngineError> {
    if let ExprKind::List(items) = &unparen(expr).kind {
        for item in items {
            if let Some(ty) = static_literal_type(item) {
                if non_numeric_leaf_class(ty) {
                    return Err(EngineError::semantic(
                        ErrorKind::InvalidArgumentType,
                        format!("{what} needs numeric lists, got {}", ty.name()),
                    )
                    .located(item.span));
                }
            }
        }
    }
    Ok(())
}

/// `replace(source, search, replace [, limit])`: a statically
/// negative limit is a compile-time value rejection. A limit of a *wrong
/// type* stays the runtime `TypeError`: the corpus pins that class for
/// `replace(…, '3')` / `replace(…, 3.0)` / `replace(…, true)` even as
/// literals, so this site deliberately does not share the literal
/// integer gate the vector dimension and the page bounds use.
fn check_replace_limit(args: &[Expr]) -> Result<(), EngineError> {
    let Some(limit) = args.get(3) else {
        return Ok(());
    };
    if static_int_value(limit).is_some_and(|value| value < 0) {
        return Err(EngineError::semantic(
            ErrorKind::InvalidArgumentValue,
            "replace limit must be non-negative".to_string(),
        )
        .located(limit.span));
    }
    Ok(())
}

/// A temporal constructor: the `(value, pattern)` form's pattern must
/// be a STRING. (A literal that cannot construct is the planner's rejection:
/// its class depends on the construction error, which the front-end boundary
/// would flatten to SyntaxError.)
fn check_temporal_call(args: &[Expr]) -> Result<(), EngineError> {
    // More than two arguments is the dispatcher's arity rejection, and the
    // zero-argument clock read has no pattern: neither is this rule's
    // business.
    if args.len() > 2 {
        return Ok(());
    }
    let Some(pattern) = args.get(1) else {
        return Ok(());
    };
    require_static_type(pattern, STRING_OR_NULL, string_type_mismatch)
}

/// `allReduce(acc = <init>, x IN <list> | <expr>, <predicate>)`: a static
/// non-list source or statically non-boolean predicate is a compile-time type
/// error. The predicate may be the accumulator itself, whose static type is
/// the init expression.
fn check_all_reduce(
    r: &relate_parser::AllReduceExpr,
    preview: PreviewFeatures,
) -> Result<(), EngineError> {
    require_list_operand(&r.list_expr, "allReduce() needs a list")?;
    // A predicate that is the accumulator itself has the init expression's
    // static type: resolve the effective predicate once.
    let predicate_is_accumulator = expr_is_bare_var(&r.predicate, &r.accumulator);
    let effective_predicate = if predicate_is_accumulator {
        &r.init_expr
    } else {
        &r.predicate
    };
    // The boolean-position policy, the same classifier the operator arms
    // and the predicate roots read; the dispatcher binds this position's
    // own operand-mismatch sentence (the literal and temporal rules
    // share it) and ADR-0715's shared coercion sentence for the list
    // rule — one sentence per rule across every boolean position, no
    // arm-by-arm restatement.
    boolean_operand_check(effective_predicate, preview).reject(|_| {
        EngineError::semantic(
            ErrorKind::InvalidArgumentType,
            "allReduce() predicate must be boolean".to_string(),
        )
        .located(effective_predicate.span)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- Statically-typed builtin-call arguments: compile-time rejections ----
    //
    // Neo4j rejects a *literal* argument of the wrong type (or outside its
    // value domain) during semantic analysis; the front end owns that
    // decision, and the runtime evaluator keeps its backstop for values whose
    // type is only known per row. These tests pin the compile-time half.

    fn parse_and_check_static_calls(query: &str) -> Result<(), EngineError> {
        let stmt = relate_parser::parse(query).expect("parse");
        validate_static_call_types(StmtRef::Real(&stmt), PreviewFeatures::none())
    }

    fn assert_rejected(queries: &[&str]) {
        for query in queries {
            assert!(
                parse_and_check_static_calls(query).is_err(),
                "`{query}` must be rejected at compile time"
            );
        }
    }

    fn assert_accepted(queries: &[&str]) {
        for query in queries {
            assert!(
                parse_and_check_static_calls(query).is_ok(),
                "`{query}` must not be rejected by the static pass"
            );
        }
    }

    #[test]
    fn vector_constructor_static_rejections() {
        assert_rejected(&[
            // Unsupported / null coordinate type.
            "RETURN vector([1, 2, 3], 3, STRING) AS r",
            "RETURN vector([1, 2, 3], 3, ANY) AS r",
            "RETURN vector([1, 2, 3], 3, null) AS r",
            // Dimension outside 1..=4096.
            "RETURN vector([1, 2, 3], 0, INTEGER) AS r",
            "RETURN vector([1, 2, 3], -5, INTEGER) AS r",
            "RETURN vector([1, 2, 3], 8192, INTEGER) AS r",
            // A statically non-integer dimension is the same literal gate.
            "RETURN vector([1, 2, 3], 'three', INTEGER) AS r",
            "RETURN vector([1, 2, 3], 3.5, INTEGER) AS r",
            // Non-numeric coordinate literal.
            "RETURN vector([true], 1, INTEGER) AS r",
            // Malformed string-coordinate literal.
            "RETURN vector(\"1, 2, 3\", 3, INTEGER) AS r",
            "RETURN vector(\"[1, 2, 3\", 3, INTEGER) AS r",
            "RETURN vector(\"[6 005, 5]\", 2, FLOAT32) AS r",
            // One argument is an argument-count error.
            "RETURN vector([1, 2, 3]) AS r",
        ]);
        assert_accepted(&[
            "RETURN vector([1, 2, 3], 3, INTEGER) AS r",
            "RETURN vector(\"[1, 2, 3]\", 3, INTEGER) AS r",
            // A non-numeric but valid value token is live's run-time type
            // mismatch, not a compile-time input error.
            "RETURN vector(\"[foo, bar]\", 2, INTEGER) AS r",
            // A caller's own parameter keeps the runtime decision.
            "RETURN vector($p, 3, INTEGER) AS r",
        ]);
    }

    #[test]
    fn vector_similarity_static_argument_types() {
        assert_rejected(&[
            "RETURN vector.similarity.cosine(42, [1, 0]) AS r",
            "RETURN vector.similarity.euclidean([1, 0], 'not a vector') AS r",
            "RETURN vector.similarity.cosine([true, false], [1, 0]) AS r",
            "RETURN vector.similarity.cosine(['a', 'b'], [1, 0]) AS r",
            "RETURN vector.similarity.cosine([[1, 2], [3, 4]], [1, 0]) AS r",
        ]);
        assert_accepted(&[
            "RETURN vector.similarity.cosine([1, 0], [1, 0]) AS r",
            // A null element is a value-level (runtime) fault, not a static
            // type fault.
            "RETURN vector.similarity.cosine([1, null], [1, 0]) AS r",
            "RETURN vector.similarity.cosine($p, [1, 0]) AS r",
        ]);
    }

    #[test]
    fn string_and_arity_static_rejections() {
        assert_rejected(&[
            "RETURN char_length([1, 2, 3])",
            "RETURN character_length(42)",
            "RETURN NULLIF(1) AS x",
            "RETURN NULLIF(1, 2, 3) AS x",
            "RETURN format(date('2024-06-27'), 'yyyy', 'extra') AS x",
            "RETURN replace('woof', 'woof', 'meow', -1) AS x",
        ]);
        assert_accepted(&[
            "RETURN char_length('abc')",
            "RETURN char_length($p)",
            "RETURN NULLIF(1, 2) AS x",
            "RETURN format(date('2024-06-27'), 'yyyy') AS x",
            "RETURN replace('woof', 'woof', 'meow', 1) AS x",
            // A non-integer limit keeps the runtime `TypeError` the corpus
            // pins; the literal integer gate does not apply at this site.
            "RETURN replace('woof', 'woof', 'meow', 'one') AS x",
        ]);
    }

    /// The shared contract carries a bare detail; the typed channel adds
    /// the `InvalidNumberOfArguments` token exactly once. Both alias
    /// spellings render the one text — the reference's direction-split
    /// sentences (live 2026.10.2, probed 2026-12-05: the canonical
    /// spelling however the user spelled the name, `nullIf`'s CamelCase
    /// included).
    #[test]
    fn char_length_and_nullif_arity_rejections_render_the_directed_sentences() {
        for (query, sentence) in [
            (
                "RETURN char_length() AS x",
                "Insufficient parameters for function 'character_length'",
            ),
            (
                "RETURN character_length('a', 'b') AS x",
                "Too many parameters for function 'character_length'",
            ),
            (
                "RETURN nullIf() AS x",
                "Insufficient parameters for function 'nullIf'",
            ),
            (
                "RETURN NULLIF(1) AS x",
                "Insufficient parameters for function 'nullIf'",
            ),
            (
                "RETURN nullif(1, 2, 3) AS x",
                "Too many parameters for function 'nullIf'",
            ),
        ] {
            let err = parse_and_check_static_calls(query).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidNumberOfArguments, "{query}");
            assert_eq!(
                err.to_string(),
                format!("InvalidNumberOfArguments: {sentence}"),
                "{query}"
            );
        }
    }

    /// `keys()`'s wrong-count call is the compile-time arity rejection
    /// — the reference server's own direction-split sentences (live
    /// 2026.10.2, probed 2026-12-04 in both dialect modes: too few is
    /// `Insufficient parameters…`, too many is `Too many parameters…`)
    /// — and it wins ahead of the boolean-position coercion the call's
    /// list return would raise: the call-argument rules run before the
    /// operator rules, and the arity guard declines the boolean
    /// policy's own answer for the call.
    #[test]
    fn keys_wrong_count_is_the_arity_rejection_ahead_of_any_coercion() {
        for (query, sentence) in [
            (
                "RETURN keys() AS x",
                "Insufficient parameters for function 'keys'",
            ),
            (
                "RETURN keys(1, 2) AS x",
                "Too many parameters for function 'keys'",
            ),
        ] {
            let err = parse_and_check_static_calls(query).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidNumberOfArguments, "{query}");
            assert_eq!(
                err.to_string(),
                format!("InvalidNumberOfArguments: {sentence}"),
                "{query}"
            );
        }
        // The boolean-position battery's own pass admits the call — the
        // arity guard declines its answer — so the call-argument rules'
        // rejection (the first pass in the boundary's sequence) is the
        // one that reaches the user; the engine-level pin
        // (`a_malformed_call_answers_its_own_rejection_first`) covers
        // the sequence end to end.
        assert!(super::super::static_types::parse_and_check_static_ops(
            "MATCH (n) WHERE keys() RETURN n"
        )
        .is_ok());
    }

    /// The statically-typed input table's literal half — the
    /// case-conversion family and `char_length()` — rejects a
    /// statically-known non-string argument with live's sentence
    /// (2026.10.2: `Type mismatch: expected String but was Integer`, the
    /// CamelCase kind name, whatever the called spelling), under the
    /// InvalidArgumentType class the front boundary reports as a
    /// SyntaxError. The table's other families (trim, split, the numeric
    /// and entity slots, …) carry the same rule through the one shared
    /// per-call check; their pins live in `static_args`' tests.
    #[test]
    fn static_string_inputs_reject_a_statically_non_string_argument() {
        for (query, kind) in [
            ("RETURN char_length(42) AS v", "Integer"),
            // A list literal renders its uniform element kind (live:
            // `… but was List<Integer>`).
            ("RETURN character_length([1]) AS v", "List<Integer>"),
            ("RETURN toUpper(1) AS v", "Integer"),
            ("RETURN toUpper(true) AS v", "Boolean"),
            ("RETURN toUpper(1.5) AS v", "Float"),
            ("RETURN toUpper(['a']) AS v", "List<String>"),
            ("RETURN toUpper({a: 1}) AS v", "Map"),
            ("RETURN toLower(['ABC']) AS v", "List<String>"),
            ("RETURN UPPER(1) AS v", "Integer"),
            ("RETURN LOWER(true) AS v", "Boolean"),
            ("RETURN upper([1, 2, 3]) AS v", "List<Integer>"),
            ("RETURN lower({a: 1}) AS v", "Map"),
            // Decided constant expressions, not only literals.
            ("RETURN toLower(1 + 2) AS v", "Integer"),
            ("RETURN toUpper(1 / 0) AS v", "Integer"),
            ("RETURN toUpper(-1.5) AS v", "Float"),
            ("RETURN toUpper(1 = 1) AS v", "Boolean"),
            ("RETURN toUpper(NOT true) AS v", "Boolean"),
            // Every position the clause walk reaches: an empty MATCH, a
            // never-taken branch, a short-circuited operand, a SET value.
            ("MATCH (n:Nope) RETURN toUpper(1) AS v", "Integer"),
            ("RETURN CASE WHEN false THEN toUpper(1) END AS v", "Integer"),
            ("RETURN false AND toUpper(1) = 'X' AS v", "Integer"),
            ("MATCH (n:Nope) SET n.p = toLower(true)", "Boolean"),
        ] {
            let err = parse_and_check_static_calls(query)
                .expect_err(&format!("`{query}` must be rejected at compile time"));
            assert_eq!(err.kind(), ErrorKind::InvalidArgumentType, "{query}");
            assert_eq!(
                err.to_string(),
                format!("InvalidArgumentType: Type mismatch: expected String but was {kind}"),
                "{query}"
            );
        }
    }

    /// What stays green in the battery's env-less half: a STRING or NULL
    /// argument, every argument whose type this pass cannot decide — a
    /// property read, an unbound parameter, a call whose declared return
    /// no table carries, a `+` with a null operand — and every other
    /// argument count. The clause-ordered pass (`static_args`) owns the
    /// verdicts that need the surrounding scope: a variable carrying a
    /// statically-known kind, a bound parameter, an entity.
    #[test]
    fn static_string_inputs_keep_strings_null_runtime_typed_values_and_other_counts() {
        assert_accepted(&[
            "RETURN toUpper('a') AS v",
            "RETURN toLower(null) AS v",
            "RETURN UPPER('a' + 1) AS v",
            "RETURN toUpper($p) AS v",
            "MATCH (n) RETURN toLower(n.name) AS v",
            "WITH 1 AS x RETURN toUpper(x) AS v",
            "RETURN toUpper(toString(1)) AS v",
            "RETURN toUpper(null + 1) AS v",
            "RETURN toUpper(1, 2) AS v",
            "RETURN toUpper() AS v",
        ]);
    }

    /// The temporal pattern and the `=~` operand (the operator pass's
    /// site) render the same STRING mismatch sentence the builtin inputs
    /// do (live: `… but was Integer`), each under its own class.
    #[test]
    fn every_string_operand_site_renders_the_one_mismatch_sentence() {
        type Pass = fn(&str) -> Result<(), EngineError>;
        let operator_pass: Pass = super::super::static_types::parse_and_check_static_ops;
        for (query, pass) in [
            (
                "RETURN date('2020-01-01', 42) AS x",
                parse_and_check_static_calls as Pass,
            ),
            ("RETURN toUpper(42) AS x", parse_and_check_static_calls),
            ("WITH 'a' AS a WHERE a =~ 13 RETURN a", operator_pass),
        ] {
            let err = pass(query).unwrap_err();
            assert!(
                err.to_string()
                    .ends_with("Type mismatch: expected String but was Integer"),
                "{query}: {err}"
            );
        }
    }

    #[test]
    fn temporal_pattern_static_rejections() {
        // A literal that cannot *construct* is the planner's rejection (its
        // class follows the construction error);
        // `relate::tests::compile_time_error_classes` covers the end-to-end
        // `date('2022-1')` class.
        assert_rejected(&[
            "RETURN date('2020-01-01', 42) AS x",
            "RETURN duration('5 seconds', 42) AS x",
        ]);
        assert_accepted(&[
            "RETURN date('2020-01-01') AS x",
            "RETURN datetime('2020-01-01T00:00:00Z') AS x",
            // A caller's own parameter keeps the runtime decision.
            "RETURN date($p) AS x",
        ]);
    }

    #[test]
    fn quantifier_and_allreduce_static_operand_types() {
        assert_rejected(&[
            "RETURN any(x IN 5 WHERE x > 0) AS result",
            "RETURN allReduce(acc = 0, x IN 5 | acc + x, acc < 5) AS result",
        ]);
        assert_accepted(&[
            "RETURN any(x IN [1, 2] WHERE x > 0) AS result",
            "RETURN allReduce(acc = 0, x IN [1, 2] | acc + x, acc < 5) AS result",
            "RETURN any(x IN $l WHERE x > 0) AS result",
        ]);
    }

    /// The boolean-position rules at the `allReduce()` predicate: one
    /// row per rule, the rejection and its own sentence asserted
    /// together — the literal and temporal operand-mismatch rules this
    /// position's own sentence, the list rule its one coercion
    /// sentence. One sentence per rule across every boolean position,
    /// and no query executed twice.
    #[test]
    fn all_reduce_predicate_shapes_reject_with_their_rules_sentences() {
        for (query, sentence) in [
            // The predicate is the accumulator itself, whose static type
            // is the integer init expression — the literal rule.
            (
                "RETURN allReduce(acc = 0, x IN [1, 2, 3] | acc + x, acc) AS result",
                "allReduce() predicate must be boolean",
            ),
            // ADR-0715's builtin rule reaches this position too: a
            // list-returning call as the predicate is the same knowable
            // violation, under the list rule's one sentence (live
            // 2026.10.2: the call arm answers the comprehension arm's).
            (
                "RETURN allReduce(acc = true, x IN [1, 2] | acc, tail([1])) AS result",
                "Coercion of list to boolean is not allowed. Please use `NOT isEmpty(...)` instead.",
            ),
            // The temporal constructor's declared result domain is never
            // a boolean either — the third rule, back at this position's
            // own sentence.
            (
                "RETURN allReduce(acc = 0, x IN [1, 2] | acc + x, date('2024-01-01')) AS result",
                "allReduce() predicate must be boolean",
            ),
            // The family's non-constructor half reads the same position
            // (REL8-2761): a clock spelling as the predicate.
            (
                "RETURN allReduce(acc = 0, x IN [1, 2] | acc + x, date.realtime()) AS result",
                "allReduce() predicate must be boolean",
            ),
            // A list comprehension as the predicate: the comprehension
            // rule's own coercion sentence, at this boolean position too.
            (
                "RETURN allReduce(acc = 0, x IN [1, 2] | acc + x, [y IN [1] | y]) AS result",
                "Coercion of list to boolean is not allowed. Please use `NOT isEmpty(...)` instead.",
            ),
        ] {
            let err = parse_and_check_static_calls(query)
                .expect_err(&format!("`{query}` must be rejected at compile time"));
            let text = err.to_string();
            assert!(text.contains(sentence), "`{query}`: {text}");
        }
    }

    #[test]
    fn in_transactions_concurrency_is_statically_typed() {
        assert_rejected(&["CALL { CREATE (n) } IN null CONCURRENT TRANSACTIONS"]);
        assert_accepted(&["CALL { CREATE (n) } IN 2 CONCURRENT TRANSACTIONS"]);
    }

    // ---- ADR-0688: toString() renders every list — no static rejection ----

    #[test]
    fn tostring_accepts_every_list_literal_and_the_ornull_spelling() {
        // Every list spelling plans statically — homogeneous literals
        // included (ADR-0688: the value layer renders them; the old
        // static homogeneous-`LIST<T>` rejection is retired) —
        // and `toStringOrNull()` never raises here.
        assert_accepted(&[
            "RETURN toString([1, 2]) AS result",
            "RETURN toString(['a', 'b']) AS result",
            "RETURN toString([true, false]) AS result",
            "RETURN toString([1, 2.0]) AS result",
            "RETURN toString([[1]]) AS result",
            "RETURN toString([{a: 1}]) AS result",
            "RETURN toString([1 + 1, 2]) AS result",
            "CYPHER 25 RETURN toString([1, 2]) AS result",
            "RETURN toString([]) AS result",
            "RETURN toString([1, 'a']) AS result",
            "RETURN toString([1, null, 'a']) AS result",
            "RETURN toString([true, null]) AS result",
            "RETURN toString($p) AS result",
            "UNWIND [[1, 2]] AS xs RETURN toString(xs) AS result",
            "MATCH (n) RETURN toString(n.ids) AS result",
            "RETURN toString(1) AS result",
            "RETURN toString({a: 1}) AS result",
            "RETURN toStringOrNull([1, 2]) AS result",
            "RETURN toStringOrNull(['a', 'b']) AS result",
        ]);
    }

    /// REL8-2289: `keys()` statically rejects a literal of the wrong kind
    /// with live's full 22G03 sentence — one row per statically-typed
    /// kind outside the map-or-null family.
    #[test]
    fn keys_rejects_a_wrong_kind_literal_with_lives_text() {
        for (query, kind) in [
            ("RETURN keys('HELLO')", "String"),
            ("RETURN keys(1)", "Integer"),
            ("RETURN keys(true)", "Boolean"),
            ("RETURN keys([1, 2])", "List"),
            ("RETURN keys(1.5)", "Float"),
        ] {
            let err = parse_and_check_static_calls(query)
                .expect_err(&format!("`{query}` must be rejected at compile time"));
            let want = format!("Type mismatch: expected Map, Node or Relationship but was {kind}");
            assert!(
                err.to_string().contains(&want),
                "`{query}` must carry `{want}`, got {err}"
            );
        }
    }

    /// `properties()` renders its rejected kind through the same
    /// CamelCase mapping `keys()` uses — pinned so the shared rendering
    /// cannot drift between the two texts.
    #[test]
    fn properties_rejects_a_wrong_kind_literal_with_the_shared_rendering() {
        let err = parse_and_check_static_calls("RETURN properties('x')")
            .expect_err("properties('x') must be rejected at compile time");
        assert!(
            err.to_string()
                .contains("properties() requires a node, relationship, or map, got String"),
            "properties() must render the kind through camel_name, got {err}"
        );
    }

    #[test]
    fn keys_null_map_and_runtime_operands_stay_green() {
        assert_accepted(&[
            "RETURN keys(null) AS k",
            "RETURN keys({a: 1}) AS k",
            "MATCH (n) RETURN keys(n) AS k",
            "WITH 's' AS x RETURN keys(x) AS k",
        ]);
    }
}
