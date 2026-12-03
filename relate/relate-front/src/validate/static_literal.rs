//! The literal-type and constant vocabulary the static validation rules
//! share: the statically-known kind and value of a literal expression (the
//! core [`LiteralValueKind`] table), the arithmetic, concat, regex and
//! negate operator sets, the boolean-position policy
//! ([`boolean_operand_check`]
//! and its answers' sentence bindings — the list rule's one dispatcher
//! [`list_coercion_error`] selects the coercion sentence by the
//! construction the answer carries; each position binds its own
//! literal-rule sentence), the list-operand
//! gate ([`require_list_operand`] with the temporal-domain rejection
//! [`reject_temporal_operand`]), the operand-level temporal
//! classification ([`temporal_operand_kind`]), the deny-set static rejection
//! ([`reject_static_type_in`]), and the constant fold. The one
//! lower home [`super::static_types`] (the operator gate),
//! [`super::static_calls`] (the builtin-call argument rules) and
//! [`super::static_arithmetic`] (the quantifier/`reduce()` arithmetic
//! rules) build on, so none imports the other's vocabulary.

use relate_core::{builtin_returns_list, temporal::TemporalKind, LiteralValueKind, Value};
use relate_error::{EngineError, ErrorKind};
use relate_parser::{Expr, LiteralValue};

use crate::ast::tree::{is_boolean_operator, unparen};

/// The env-less default of [`static_type_in`]: every variable is
/// runtime-decided.
pub(super) fn static_literal_type(expr: &Expr) -> Option<LiteralValueKind> {
    static_type_in(expr, &|_| None)
}

/// The one expression-type resolver, with an optional variable
/// environment: a caller holding decided variable types — `reduce`'s
/// accumulator and element — supplies them here and the resolver answers
/// the body's type through the same operator table.
///
/// The static type of an expression, or `None` when the type cannot be
/// determined without evaluation (an unbound variable, a parameter,
/// property access, function calls, `CASE`, ...). `Paren` is transparent.
///
/// Literals are the base case; the operators extend it, so a constant
/// expression whose *value* a content check cannot materialize (mixed
/// Int/Float arithmetic, division, a comparison, `NOT`) still has a
/// decided type. Inference is deliberately one-sided: it only answers
/// where the operator's result type is certain for the operand types
/// (numeric arithmetic over numerics, `+`'s String concatenation over
/// non-container scalars, comparisons and boolean operators), and returns
/// `None` everywhere else (`+` with a container or null operand may be
/// append/propagation, so it stays runtime-decided).
pub(super) fn static_type_in(
    expr: &Expr,
    env: &impl Fn(&relate_names::SmallName) -> Option<LiteralValueKind>,
) -> Option<LiteralValueKind> {
    match unparen(expr) {
        // A literal, or a plan-cache placeholder for one (ADR-0503): the
        // value fold decides the type. A caller's own parameter is `None`
        // and is checked at runtime.
        Expr::Literal(_) | Expr::Parameter(_) => static_value_kind(expr),
        Expr::Variable(name) => env(name),
        Expr::List(_) => Some(LiteralValueKind::List),
        Expr::Map(_) => Some(LiteralValueKind::Map),
        Expr::Unary(unary) => match unary.op {
            "NOT" => Some(LiteralValueKind::Boolean),
            // A sign is transparent to the operand's numeric type — the
            // lexicon's pair, never a re-derived spelling.
            op if is_negate_operator(op) || is_unary_plus_operator(op) => {
                static_type_in(&unary.expr, env).filter(|ty| ty.is_numeric())
            }
            _ => None,
        },
        Expr::Binary(binary) => static_binary_type(binary.op, &binary.left, &binary.right, env),
        Expr::Comparison(_) => Some(LiteralValueKind::Boolean),
        _ => None,
    }
}

/// The literal kind of the statically-known *value* `expr` spells — the one
/// "folded value's kind" derivation, read by [`static_literal_type`]'s
/// literal/placeholder arm and by [`require_integer_argument`].
pub(super) fn static_value_kind(expr: &Expr) -> Option<LiteralValueKind> {
    static_value(expr).and_then(|value| LiteralValueKind::of_value(&value))
}

/// The element literal kinds of a list *literal*, or of the plan-cache
/// placeholder that replaced one (ADR-0503); `None` for any other spelling.
/// The one list-source derivation both list predicates read, so the
/// placeholder rule lives once.
pub(super) fn static_list_element_kinds(list: &Expr) -> Option<Vec<Option<LiteralValueKind>>> {
    match unparen(list) {
        Expr::List(items) => Some(items.iter().map(static_literal_type).collect()),
        Expr::Parameter(name) => match relate_core::auto_literal(name) {
            Some(Value::List(items)) => {
                Some(items.iter().map(LiteralValueKind::of_value).collect())
            }
            _ => None,
        },
        _ => None,
    }
}

/// The statically-known *value* an expression spells: a literal, a list
/// literal of them, a sign over one, and a plan-cache placeholder (ADR-0503).
/// A caller's own parameter and every non-literal expression are `None`.
/// [`constant_value`] layers its map marker and arithmetic fold on top.
pub(super) fn static_value(expr: &Expr) -> Option<Value> {
    match unparen(expr) {
        Expr::Literal(LiteralValue::Null) => Some(Value::Null),
        Expr::Literal(LiteralValue::Bool(value)) => Some(Value::Bool(*value)),
        Expr::Literal(LiteralValue::Integer(value)) => Some(Value::Int(*value)),
        Expr::Literal(LiteralValue::Float(value)) => Some(Value::Float(*value)),
        Expr::Literal(LiteralValue::String(value)) => Some(Value::String(value.as_str().into())),
        Expr::List(items) => {
            Value::checked_list(items.iter().map(static_value).collect::<Option<Vec<_>>>()?).ok()
        }
        Expr::Parameter(name) => relate_core::auto_literal(name),
        Expr::Unary(unary) if is_unary_plus_operator(unary.op) => static_value(&unary.expr),
        Expr::Unary(unary) if is_negate_operator(unary.op) => match static_value(&unary.expr)? {
            Value::Int(value) => value.checked_neg().map(Value::Int),
            Value::Float(value) => Some(Value::Float(-value)),
            _ => None,
        },
        _ => None,
    }
}

/// The statically-known integer value of `expr` ([`static_value`] projected
/// to `i64`); `None` for anything else.
pub(super) fn static_int_value(expr: &Expr) -> Option<i64> {
    match static_value(expr)? {
        Value::Int(value) => Some(value),
        _ => None,
    }
}

/// The statically-known string value of `expr` ([`static_value`] projected
/// to a string); `None` for anything else.
pub(super) fn static_string_value(expr: &Expr) -> Option<String> {
    match static_value(expr)? {
        Value::String(value) => Some(value.to_string()),
        _ => None,
    }
}

/// The one membership predicate: `Some(ty)` when `ty` is known and outside
/// `allowed`; an undecided type is deferred to the runtime. Read per
/// expression by [`static_type_outside`] and per list element by the
/// index-hint rule.
pub(super) fn outside(
    ty: Option<LiteralValueKind>,
    allowed: &[LiteralValueKind],
) -> Option<LiteralValueKind> {
    ty.filter(|ty| !allowed.contains(ty))
}

/// The statically-known type of `expr` when it is outside `allowed` — the one
/// view of [`outside`] the operator checks read: an undecided type is
/// deferred to the runtime, and so is any type the site admits (`Null` is
/// listed by each site that accepts it). The caller authors the rejection.
pub(super) fn static_type_outside(
    expr: &Expr,
    allowed: &[LiteralValueKind],
) -> Option<LiteralValueKind> {
    outside(static_literal_type(expr), allowed)
}

/// The one static-argument rejection decision every gate below spells: an
/// undecided type is deferred to the runtime, a known type inside `allowed`
/// passes, and anything else is the caller's authored sentence under the
/// caller's error class.
fn reject_static_type(
    ty: Option<LiteralValueKind>,
    allowed: &[LiteralValueKind],
    kind: ErrorKind,
    detail: impl FnOnce(&LiteralValueKind) -> String,
) -> Result<(), EngineError> {
    match outside(ty, allowed) {
        Some(ty) => Err(EngineError::semantic(kind, detail(&ty))),
        None => Ok(()),
    }
}

/// Reject `expr` when its static type is outside `allowed`, with the
/// caller's authored sentence, under the `InvalidArgumentType` class. An
/// undecided type is deferred to the runtime. The one gate most static
/// checks spell.
pub(super) fn require_static_type(
    expr: &Expr,
    allowed: &[LiteralValueKind],
    detail: impl FnOnce(&LiteralValueKind) -> String,
) -> Result<(), EngineError> {
    require_static_type_kind(expr, allowed, ErrorKind::InvalidArgumentType, detail)
}

/// The one list-operand gate the `IN`, quantifier and `allReduce()` list
/// positions read, both halves stated once: a statically-known operand
/// outside `LIST_OR_NULL` is the position's rejection, and a
/// temporal-returning builtin call is the same rejection —
/// [`reject_temporal_operand`] owns that half, the list positions
/// keeping their own sentence. `phrase` is the position's own sentence
/// head (`"IN requires a list"`, `"quantifier needs a list"`), so each
/// position keeps its authored wording while one gate owns the rule.
pub(super) fn require_list_operand(operand: &Expr, phrase: &str) -> Result<(), EngineError> {
    require_static_type(operand, LIST_OR_NULL, |ty| {
        format!("{phrase}, got {}", ty.name())
    })?;
    reject_temporal_operand(operand, |_| format!("{phrase}, got a temporal value"))
}

/// The one spelling of live's STRING-operand mismatch sentence — `Type
/// mismatch: expected String but was Integer`, the offending kind in its
/// CamelCase name — that every STRING-requiring static site renders (the
/// `=~` operand, the temporal constructors' pattern, the statically-typed
/// STRING builtin inputs); each site keeps its own error class.
pub(super) fn string_type_mismatch(ty: &LiteralValueKind) -> String {
    format!("Type mismatch: expected String but was {}", ty.camel_name())
}

/// The temporal kind a direct builtin call's catalog-declared return
/// type carries: the constructors, the clock spellings (`date.realtime()`,
/// `datetime.transaction()`, …) and the value-accessing builtins
/// (`duration.between()`, `<kind>.truncate()`, `datetime.fromepoch()`, …)
/// all declare one temporal value or null as their result domain,
/// knowable by the call's name alone, whatever its arguments spell
/// (REL8-2761 — the constructor-only classification let the accessor
/// spellings past the absorbing-constant fold). The classifier is
/// case-insensitive and allocates nothing, so no caller folds or copies
/// the name first. `None` for every other call; the static rules read
/// it through [`temporal_operand_kind`], its operand-level shape.
fn temporal_return_kind(call: &relate_parser::FunctionCallExpr) -> Option<TemporalKind> {
    call.name
        .with_str(relate_core::temporal::builtin_temporal_kind)
}

/// The temporal kind an *operand* spells when it is a direct builtin
/// call — [`temporal_return_kind`]'s paren-transparent operand shape, the
/// one classification walk (`unparen` → call → classifier) the static
/// rules read, so the walk cannot fork per rule: the `IN` list rule
/// ([`reject_temporal_operand`]), the boolean-position policy
/// ([`boolean_operand_check`]) and the unary-minus duration rule
/// (`static_types`' negation gate). `None` for every other operand —
/// the kind of a row-decided value is the runtime's to answer.
pub(super) fn temporal_operand_kind(operand: &Expr) -> Option<TemporalKind> {
    match unparen(operand) {
        Expr::FunctionCall(call) => temporal_return_kind(call),
        _ => None,
    }
}

/// The temporal-domain rejection, stated once: a temporal-returning
/// builtin call's declared result domain is one temporal value or null,
/// never what a value-reading position requires, so the position rejects
/// it with its own sentence — live Neo4j 2026.11 (Cypher 25) reports the
/// same compile-time mismatch (`Type mismatch: expected List<T> but was
/// Date`). The result type is the call's declared one, not the
/// arguments', so every argument spelling qualifies — a folding
/// constant, a parameter, a clock map, null — and the classification is
/// the one [`temporal_operand_kind`] walk, constructors and accessor
/// spellings alike (REL8-2761). `detail` receives the classified kind,
/// so a position either names it (the unary-minus arm's `expected Float
/// or Integer but was <Kind>`) or keeps its own sentence (the list
/// positions' `got a temporal value`). A list operand of temporal
/// *elements* (`x IN [date('2024-01-01')]`) is a list and stays the
/// runtime's to answer, as does every operand whose type only a row
/// decides.
pub(super) fn reject_temporal_operand(
    operand: &Expr,
    detail: impl FnOnce(TemporalKind) -> String,
) -> Result<(), EngineError> {
    if let Some(kind) = temporal_operand_kind(operand) {
        return Err(EngineError::semantic(
            ErrorKind::InvalidArgumentType,
            detail(kind),
        ));
    }
    Ok(())
}

/// [`require_static_type`] under a caller-chosen error class — the
/// operand-mismatch sites Neo4j reports as `UnexpectedSyntax` or
/// `InvalidConcatenationOperand` rather than `InvalidArgumentType`.
pub(super) fn require_static_type_kind(
    expr: &Expr,
    allowed: &[LiteralValueKind],
    kind: ErrorKind,
    detail: impl FnOnce(&LiteralValueKind) -> String,
) -> Result<(), EngineError> {
    reject_static_type(static_literal_type(expr), allowed, kind, detail)
}

/// The deny-set sibling of [`require_static_type_kind`]: reject `expr`
/// when its statically-known type is one of `denied` — the membership a
/// position that admits every kind but one reads, which no allowed set
/// can spell — under the caller's class with the caller's authored
/// detail. An undecided type is deferred to the runtime, as in every
/// gate here; the one deny-set reader today is the range-subscript
/// STRING rule (`static_types`). Its deny set lives here, beside the
/// gate that reads it — never in the allowed-set block, whose `*_OR_*`
/// shape names the opposite polarity.
pub(super) fn reject_static_type_in(
    expr: &Expr,
    denied: &[LiteralValueKind],
    kind: ErrorKind,
    detail: impl FnOnce() -> String,
) -> Result<(), EngineError> {
    match static_literal_type(expr) {
        Some(ty) if denied.contains(&ty) => Err(EngineError::semantic(kind, detail())),
        _ => Ok(()),
    }
}

/// The range-subscript rule's deny set — the one statically-known kind
/// that position refuses (a STRING operand): every other kind stays the
/// runtime's, null included, so no allowed set can spell the membership.
pub(super) const STRING_DENIED: &[LiteralValueKind] = &[LiteralValueKind::String];

/// The class a list element must not have for quantifier arithmetic: a
/// statically known literal type that is neither numeric nor null (STRING,
/// BOOLEAN, a nested LIST, a MAP). Shared by the AST arm and the plan-cache
/// `Value` arm of [`list_literal_all_non_numeric`], and by
/// `static_calls`' numeric-list gate.
pub(super) fn non_numeric_leaf_class(ty: LiteralValueKind) -> bool {
    !ty.is_numeric() && ty != LiteralValueKind::Null
}

/// The types an integer argument site admits as a statically-known literal:
/// the integer itself.
pub(super) const INTEGER_ONLY: &[LiteralValueKind] = &[LiteralValueKind::Integer];

/// [`INTEGER_ONLY`] plus a literal NULL, which the runtime owns per row.
pub(super) const INTEGER_OR_NULL: &[LiteralValueKind] =
    &[LiteralValueKind::Integer, LiteralValueKind::Null];

/// A STRING operand, plus NULL (which propagates).
pub(super) const STRING_OR_NULL: &[LiteralValueKind] =
    &[LiteralValueKind::String, LiteralValueKind::Null];

/// A LIST operand, plus NULL (which propagates).
pub(super) const LIST_OR_NULL: &[LiteralValueKind] =
    &[LiteralValueKind::List, LiteralValueKind::Null];

/// A MAP operand, plus NULL (which propagates).
pub(super) const MAP_OR_NULL: &[LiteralValueKind] =
    &[LiteralValueKind::Map, LiteralValueKind::Null];

/// `||`'s operand set: a STRING or a LIST, plus NULL.
pub(super) const STRING_OR_LIST_OR_NULL: &[LiteralValueKind] = &[
    LiteralValueKind::String,
    LiteralValueKind::List,
    LiteralValueKind::Null,
];

/// The types a boolean operand admits: BOOLEAN, plus NULL (three-valued
/// logic). One list, consulted by the boolean-position policy below.
pub(super) const BOOLEAN_OPERAND_TYPES: &[LiteralValueKind] =
    &[LiteralValueKind::Boolean, LiteralValueKind::Null];

use super::functions::function_preview_feature;

/// The boolean-position policy's answer for one operand, stated as the
/// type it is — one flat vocabulary, no nesting: a rule violation (each
/// carrying what its rejection sentence needs), an explicitly deferred
/// name, or no violation.
pub(super) enum BooleanOperandCheck {
    /// The operand may hold a boolean.
    Admitted,
    /// ADR-0566's literal rule: a statically-known non-boolean, non-null
    /// literal, with the offending kind for the sentence.
    NonBooleanLiteral(LiteralValueKind),
    /// ADR-0715's list rule: a direct builtin call whose
    /// catalog-declared return type is a list, or a list by
    /// construction. The construction rides the variant like
    /// [`Self::Temporal`]'s kind (`None` for a builtin call), so the
    /// dispatcher selects the coercion sentence by payload: a list
    /// comprehension carries the reference server's own `SyntaxError`
    /// sentence, every other shape the shared `TypeError` one.
    ListReturning(Option<ListConstruction>),
    /// The temporal-returning builtin family's declared result domain:
    /// one temporal value or null, never a boolean — constructors, clock
    /// spellings and value accessors alike (REL8-2761) — the same
    /// declared-domain fact the temporal-domain rejection reads
    /// ([`reject_temporal_operand`]), with the kind for the
    /// sentence, rendered through its CamelCase name like the literal
    /// rule's kind.
    Temporal(TemporalKind),
    /// A preview-gated name (ADR-0497 §4): not this policy's call. The
    /// admission gate — later in the boundary's validation sequence —
    /// owns the name, answering UnknownFunction while its feature is
    /// off, so every boolean position defers rather than answer for a
    /// name the catalogue must not list.
    DeferredToAdmission,
}

/// The literal rule's per-position policy: every full-policy boolean
/// position rejects a statically-known non-boolean literal, while the
/// predicate-position roots leave that rejection to the planner — its
/// 42N06 SyntaxError class is the pinned root sentence, so the front's
/// root check passes the literal answer through.
#[derive(Clone, Copy)]
pub(super) enum LiteralRule {
    /// Reject the literal through the position's operand-mismatch
    /// sentence, like every other rule.
    Reject,
    /// Pass the literal answer: the planner's own root rejection owns
    /// it.
    LeaveToThePlanner,
}

impl BooleanOperandCheck {
    /// One position's rejection decision for this answer: the two
    /// operand-mismatch rules — literal and temporal — render the kind's
    /// CamelCase name through the caller's own sentence binding (one
    /// dispatcher, so no position restates the arm set), the list rule's
    /// single arm selects the coercion sentence by the construction it
    /// carries, and a gated name defers to the admission gate. The
    /// literal arm reads the position's [`LiteralRule`] — the one
    /// parameter the policies differ by.
    pub(super) fn reject(
        self,
        literal: LiteralRule,
        operand_mismatch: impl FnOnce(&str) -> EngineError,
    ) -> Result<(), EngineError> {
        match self {
            Self::NonBooleanLiteral(kind) => match literal {
                LiteralRule::Reject => Err(operand_mismatch(kind.camel_name())),
                LiteralRule::LeaveToThePlanner => Ok(()),
            },
            Self::Temporal(kind) => Err(operand_mismatch(kind.camel_name())),
            Self::ListReturning(shape) => Err(list_coercion_error(shape)),
            Self::DeferredToAdmission | Self::Admitted => Ok(()),
        }
    }
}

/// The list-by-construction shapes, as data: the one vocabulary the
/// boolean-position policy ([`boolean_operand_check`]) and the
/// system-database graph-read policy (`validate::show`'s phrase, through
/// the projection [`is_list_by_construction`]) both read, so the "a list
/// by construction" fact is asked once.
#[derive(Clone, Copy)]
pub(super) enum ListConstruction {
    /// A list comprehension (`[x IN xs | …]`).
    Comprehension,
    /// A `COLLECT { … }` subquery expression.
    CollectSubquery,
    /// A pattern comprehension (`[(n)-->(m) | m]`).
    PatternComprehension,
}

/// The list-construction shape `expr` spells, or `None` for any other
/// expression. Paren-transparent at entry, like the module's other shape
/// resolvers (`static_type_in`, `static_value`, `constant_value`), so
/// every reader answers the same expression identically and no caller
/// remembers a precondition.
fn list_construction(expr: &Expr) -> Option<ListConstruction> {
    match unparen(expr) {
        Expr::ListComprehension(_) => Some(ListConstruction::Comprehension),
        Expr::CollectSubquery(_) => Some(ListConstruction::CollectSubquery),
        Expr::PatternComprehension(_) => Some(ListConstruction::PatternComprehension),
        _ => None,
    }
}

/// Whether the expression is a list by its construction — a `COLLECT { }`
/// subquery or a pattern comprehension: the collect-or-pattern
/// projection of [`list_construction`] the system-database graph-read
/// policy (`validate::show::system_graph_read_phrase`) reads. A list
/// comprehension is a list by construction too, but it reads no graph by
/// itself, so that policy never grouped it — the projection keeps the
/// boundary exact.
pub(super) fn is_list_by_construction(expr: &Expr) -> bool {
    matches!(
        list_construction(expr),
        Some(ListConstruction::CollectSubquery | ListConstruction::PatternComprehension)
    )
}

/// The list rule's rejection, selected by the construction the answer
/// carries: a list comprehension is the one shape the reference server
/// refuses with its own `SyntaxError` coercion sentence, naming the
/// `NOT isEmpty(…)` remedy; the `COLLECT { … }` and pattern
/// comprehensions, and the builtin calls (which carry no construction),
/// keep ADR-0715's shared `TypeError` sentence.
fn list_coercion_error(shape: Option<ListConstruction>) -> EngineError {
    match shape {
        Some(ListConstruction::Comprehension) => list_comprehension_predicate_error(),
        Some(ListConstruction::CollectSubquery | ListConstruction::PatternComprehension) | None => {
            list_returning_builtin_error()
        }
    }
}

/// ADR-0715's rejection: the reference server's coercion sentence for a
/// list-returning builtin call in a boolean position, `TypeError` class
/// — the one sentence binding every boolean position reads for the list
/// rule (positions that pin their own sentence keep it for the literal
/// rule).
fn list_returning_builtin_error() -> EngineError {
    EngineError::semantic(
        ErrorKind::TypeError,
        "invalid coercion. Cannot coerce LIST to BOOLEAN.",
    )
}

/// The list comprehension's own rejection: the reference server's
/// coercion sentence for a `[x IN xs | …]` in a boolean position,
/// `SyntaxError` class — a statically-known list type refused during
/// semantic analysis, naming the `NOT isEmpty(…)` remedy.
fn list_comprehension_predicate_error() -> EngineError {
    EngineError::semantic(
        ErrorKind::SyntaxError,
        "Coercion of list to boolean is not allowed. Please use `NOT isEmpty(...)` instead.",
    )
}

/// The boolean-position policy, detection stated once: which rule (if
/// any) the operand violates, in check order — the literal rule, then
/// the list rule (a construction shape or a list-returning call), then
/// the temporal-returning-builtin rule — with gated
/// names explicitly deferred to the admission gate. Every boolean
/// position reads this one classifier and binds its own sentence and
/// class to the violation: `static_types`' operator arms and predicate
/// roots, and `static_calls`' `allReduce()` predicate. It lives here —
/// the shared vocabulary home both siblings build on — so neither
/// validator imports the other's policy.
pub(super) fn boolean_operand_check(operand: &Expr) -> BooleanOperandCheck {
    if let Some(kind) = static_type_outside(operand, BOOLEAN_OPERAND_TYPES) {
        return BooleanOperandCheck::NonBooleanLiteral(kind);
    }
    if let Some(shape) = list_construction(operand) {
        return BooleanOperandCheck::ListReturning(Some(shape));
    }
    let operand = unparen(operand);
    if let Expr::FunctionCall(call) = operand {
        // One lowered spelling serves both lower-case-demanding name
        // facts (the gated table compares case-insensitively, the list
        // table demands lower-case).
        let name = call.name.with_str(str::to_ascii_lowercase);
        if function_preview_feature(&name).is_some() {
            return BooleanOperandCheck::DeferredToAdmission;
        }
        if builtin_returns_list(&name) {
            return BooleanOperandCheck::ListReturning(None);
        }
    }
    // The temporal kind is the operand-level classification
    // ([`temporal_operand_kind`]), read after the name gates so a
    // preview-gated name still defers to the admission gate first.
    if let Some(kind) = temporal_operand_kind(operand) {
        return BooleanOperandCheck::Temporal(kind);
    }
    BooleanOperandCheck::Admitted
}

/// The one spelling of "this argument must be an integer": reject a
/// statically-known *literal* (or plan-cache placeholder) whose type is
/// outside `allowed` ([`INTEGER_ONLY`] or [`INTEGER_OR_NULL`] — a literal
/// NULL is either deferred to the runtime, which owns the per-row decision,
/// or a compile-time type error, CIP-34's concurrency value). An expression
/// whose value the fold declines — a variable, a parameter, a constant
/// *expression* — keeps its runtime decision (ADR-0175's recorded deviation
/// for `SKIP 0.0/0.0`).
pub(super) fn require_integer_argument(
    expr: &Expr,
    what: &str,
    allowed: &[LiteralValueKind],
) -> Result<(), EngineError> {
    reject_static_type(
        static_value_kind(expr),
        allowed,
        ErrorKind::InvalidArgumentType,
        |ty| format!("{what} requires an integer value, got {}", ty.name()),
    )
}

/// The arithmetic-operator vocabulary: the six binary operators whose result
/// type is decided by their numeric operands ([`static_binary_type`]) and that
/// the static rejection rules search a body for. The one table;
/// The quantifier rule's failing-operator set is this one minus `+`, which is also string
/// concatenation and list append and so is not a guaranteed type error.
const ARITHMETIC_OPS: [&str; 6] = ["+", "-", "*", "/", "%", "^"];

/// Whether `op` is one of the [`ARITHMETIC_OPS`].
pub(super) fn is_arithmetic_op(op: &str) -> bool {
    ARITHMETIC_OPS.contains(&op)
}

/// The list/string concatenation operator (`||`): the static-layer
/// operator lexicon beside [`is_arithmetic_op`], so an operator spelling
/// lives beside the checks that read it — never inline at a use site.
pub(super) fn is_concat_operator(op: &str) -> bool {
    op == "||"
}

/// The regex match operator (`=~`): the [`is_concat_operator`] contract.
pub(super) fn is_regex_operator(op: &str) -> bool {
    op == "=~"
}

/// The unary negation operator (`-`): the [`is_concat_operator`] contract
/// — an operator spelling lives beside the checks that read it, never
/// inline at a use site.
pub(super) fn is_negate_operator(op: &str) -> bool {
    op == "-"
}

/// The unary plus operator (`+`): the [`is_negate_operator`] sibling —
/// the pair is the module's sign vocabulary, so the value fold's two
/// guards and the type resolver's sign arm read the lexicon instead of
/// re-deriving a spelling inline.
pub(super) fn is_unary_plus_operator(op: &str) -> bool {
    op == "+"
}

/// The numeric promotion of a binary arithmetic over two *numeric* kinds —
/// the one Int/Float decision, with the numeric precondition in the same
/// home: `None` unless both operands are numeric.
fn numeric_result(left: LiteralValueKind, right: LiteralValueKind) -> Option<LiteralValueKind> {
    if !left.is_numeric() || !right.is_numeric() {
        return None;
    }
    Some(
        if left == LiteralValueKind::Float || right == LiteralValueKind::Float {
            LiteralValueKind::Float
        } else {
            LiteralValueKind::Integer
        },
    )
}

/// The one `+` operand-pair classification (Neo4j's result rule): a
/// container or null operand stays runtime-decided (append/propagation);
/// a String operand makes it a String concatenation; two numerics take
/// the numeric promotion; every other pair is runtime-decided. The
/// operator table's `+` arm is its one consumer — a `reduce` body's `+`
/// reaches it through `static_type_in`/`static_binary_type` like every
/// other operator.
fn plus_result(left: LiteralValueKind, right: LiteralValueKind) -> Option<LiteralValueKind> {
    use LiteralValueKind::*;
    match (left, right) {
        // `+` with null propagates null at runtime — the pair stays
        // runtime-decided, the module's convention for every null.
        (Null, _) | (_, Null) => None,
        // A container operand makes the sum an append/merge the static
        // rule cannot rank.
        (List, _) | (_, List) | (Map, _) | (_, Map) => None,
        (String, _) | (_, String) => Some(String),
        _ => numeric_result(left, right),
    }
}

/// The one arithmetic-operator result policy: `+` takes the
/// concatenation/append classification, `^` always Float, every other
/// operator the numeric promotion — with the numeric precondition
/// [`numeric_result`] owns.
fn arithmetic_result(
    op: &str,
    left: LiteralValueKind,
    right: LiteralValueKind,
) -> Option<LiteralValueKind> {
    if op == "+" {
        return plus_result(left, right);
    }
    if op == "^" {
        return numeric_result(left, right).map(|_| LiteralValueKind::Float);
    }
    numeric_result(left, right)
}

/// The result type of a binary operator over statically-typed operands, or
/// `None` when it is not decided (a non-numeric operand of an arithmetic
/// operator, an unknown operator, an operand of unknown type).
fn static_binary_type(
    op: &str,
    left: &Expr,
    right: &Expr,
    env: &impl Fn(&relate_names::SmallName) -> Option<LiteralValueKind>,
) -> Option<LiteralValueKind> {
    match op {
        _ if is_boolean_operator(op) => Some(LiteralValueKind::Boolean),
        _ if is_arithmetic_op(op) => {
            let left = static_type_in(left, env)?;
            let right = static_type_in(right, env)?;
            arithmetic_result(op, left, right)
        }
        _ => None,
    }
}

/// A constant operand's fold outcome. `Map` is a map literal: its *type* is
/// decided by syntax alone (and rejected by the type rule at the operand or
/// as a list member), but the fold never materializes it — neither its
/// entries nor an empty-map placeholder stand in for the real value.
#[derive(Debug)]
pub(super) enum FoldedConstant {
    Value(Value),
    /// A map literal, at the operand itself or nested in a constant list.
    /// `{a: $p}` is as constant-typed as `{a: 1}`: the entries are never
    /// read, so their foldability is irrelevant.
    Map,
}

/// The constant subset the compile-time fold evaluates: [`static_value`]'s
/// literal vocabulary plus the map marker and checked arithmetic. `None` is a
/// fold decline, never an error: the expression keeps its runtime semantics,
/// and the executor's shared rule checks it on each row. A map literal
/// anywhere in a constant list is reported as [`FoldedConstant::Map`], so it
/// cannot slip past both the fold and the type check.
pub(super) fn constant_value(expr: &Expr) -> Option<FoldedConstant> {
    match unparen(expr) {
        Expr::Map(_) => Some(FoldedConstant::Map),
        Expr::List(items) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                match constant_value(item)? {
                    FoldedConstant::Value(value) => values.push(value),
                    FoldedConstant::Map => return Some(FoldedConstant::Map),
                }
            }
            Value::checked_list(values).ok().map(FoldedConstant::Value)
        }
        Expr::Binary(binary) => match (
            constant_value(&binary.left)?,
            constant_value(&binary.right)?,
        ) {
            (FoldedConstant::Value(left), FoldedConstant::Value(right)) => {
                constant_binary(binary.op, left, right).map(FoldedConstant::Value)
            }
            // A map literal under an operator is not a statically-typed
            // operand of this module's contract; the runtime decides it.
            _ => None,
        },
        other => static_value(other).map(FoldedConstant::Value),
    }
}

/// Checked constant arithmetic and string concatenation. Anything whose
/// result is not decided here (mixed numeric types, division, overflow)
/// declines the fold; its *type* is still decided by
/// [`static_literal_type`], so the operand cannot escape validation.
pub(super) fn constant_binary(op: &str, left: Value, right: Value) -> Option<Value> {
    match (op, left, right) {
        ("+" | "||", Value::String(a), Value::String(b)) => {
            Some(Value::String(format!("{a}{b}").into()))
        }
        ("+", Value::Int(a), Value::Int(b)) => a.checked_add(b).map(Value::Int),
        ("-", Value::Int(a), Value::Int(b)) => a.checked_sub(b).map(Value::Int),
        ("*", Value::Int(a), Value::Int(b)) => a.checked_mul(b).map(Value::Int),
        ("+", Value::Float(a), Value::Float(b)) => Some(Value::Float(a + b)),
        ("-", Value::Float(a), Value::Float(b)) => Some(Value::Float(a - b)),
        ("*", Value::Float(a), Value::Float(b)) => Some(Value::Float(a * b)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::tree::tests::return_expr_of;

    /// The recognizer owns the paren transparency, like the module's
    /// other shape resolvers: a parenthesised construction answers
    /// exactly like its bare twin. The boolean policy's *typed* answer
    /// pins the comprehension half; the collect-or-pattern rows pin the
    /// SHOW policy's projection, comprehensions excluded by design.
    #[test]
    fn the_list_construction_recognizer_is_paren_transparent() {
        for query in ["RETURN [x IN [1] | x] AS c", "RETURN ([x IN [1] | x]) AS c"] {
            let expr = return_expr_of(query);
            assert!(
                matches!(
                    boolean_operand_check(&expr),
                    BooleanOperandCheck::ListReturning(Some(ListConstruction::Comprehension))
                ),
                "`{query}` must answer the comprehension construction"
            );
        }
        for (query, collect_or_pattern) in [
            ("RETURN (COLLECT { MATCH (m) RETURN m }) AS c", true),
            ("RETURN ([(n)-->(m) | m]) AS c", true),
            // The projection stays narrow: a comprehension is a list by
            // construction but reads no graph, so the SHOW policy never
            // groups it.
            ("RETURN ([x IN [1] | x]) AS c", false),
        ] {
            let expr = return_expr_of(query);
            assert_eq!(
                is_list_by_construction(&expr),
                collect_or_pattern,
                "`{query}`"
            );
        }
    }
}
