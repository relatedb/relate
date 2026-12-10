//! The bound-parameter view a variable-length hop bound reads
//! (ADR-0869): what `$name` is, as far as a bound needs to know.

/// What a hop-bound parameter resolved to. The caller (the front, which owns
/// the parameter values) maps its own value type onto this one, so the
/// parser carries no value representation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HopArg {
    /// No parameter of that name is bound.
    Unbound,
    /// Bound to NULL.
    Null,
    /// Bound to an integer.
    Int(i64),
    /// Bound to a value that is not an integer; the payload names its type
    /// for the error text.
    NotInteger(String),
}

/// The lookup a parameterized parse carries: parameter name to [`HopArg`].
pub type HopArgs<'a> = &'a dyn Fn(&str) -> HopArg;

/// A parsed statement with whether any variable-length hop bound came from a
/// parameter: such a statement's plan depends on parameter values and must
/// not be cached.
#[derive(Debug)]
pub struct ParsedStatement {
    pub statement: crate::ast::Statement,
    pub hop_params_used: bool,
}
