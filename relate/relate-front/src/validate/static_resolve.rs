//! The one statically-known-argument resolution the parameter-aware
//! rules share: the resolved shape (a decided kind plus the caller
//! parameter it *is* when it is one) and the parameter rung (the
//! placeholder/parameter ladder). The typed-builtin-argument rules
//! (`static_args`) and the `||` operand rule (`static_concat`) both
//! build on this module — the lower shared layer between them, so the
//! resolution and its decline rules are stated once.

use std::collections::BTreeMap;

use relate_core::{StaticArgKind, Value};

/// One resolved operand: its statically-known kind, and the caller
/// parameter it *is* when it is one — live's sentence for a parameter
/// argument names the parameter (`Type mismatch for parameter 'p': …`,
/// `Invalid input '<kind>' for parameter: <name>. …`), while a
/// parameter's value reaching the rule through a variable keeps the
/// plain sentence.
pub(super) struct ResolvedArg {
    pub(super) kind: StaticArgKind,
    pub(super) parameter: Option<String>,
}

impl ResolvedArg {
    /// The plain, non-parameter resolution — the constructor the
    /// argument rules' own arms and the `||` operand rule's decided
    /// operands share.
    pub(super) fn of_kind(kind: StaticArgKind) -> Self {
        Self {
            kind,
            parameter: None,
        }
    }
}

/// The one parameter resolution every parameter-aware rule reads: a
/// plan-cache placeholder stands for the literal it replaced (ADR-0503,
/// the plain sentence), a caller parameter reads its bound kind and
/// carries its name for the parameter sentence, and a parameter that
/// binds no kind the model knows (absent, or a byte array) declines —
/// the runtime's.
pub(super) fn resolve_parameter(
    name: &str,
    params: &BTreeMap<String, Value>,
) -> Option<ResolvedArg> {
    if let Some(value) = relate_core::auto_literal(name) {
        return Some(ResolvedArg::of_kind(StaticArgKind::of_literal_value(
            &value,
        )));
    }
    params
        .get(name)
        .and_then(StaticArgKind::of_param_value)
        .map(|kind| ResolvedArg {
            kind,
            parameter: Some(name.to_string()),
        })
}
