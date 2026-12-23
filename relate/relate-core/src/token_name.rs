//! The one token-name rule (ADR-1027): a label, relationship type or
//! property key is neither empty nor NUL-bearing. The predicate and the
//! refusal text every surface renders for it live here; each surface keeps
//! only its own error kind.

/// The one token-name predicate: a label, relationship type or property
/// key is neither empty nor NUL-bearing. Every surface that validates a
/// token name consults this and keeps only its own authored error.
pub fn is_valid_token_name(name: &str) -> bool {
    !name.is_empty() && !name.contains('\0')
}

/// The refusal text for a name [`is_valid_token_name`] refuses (Neo4j's
/// wording and 42I11 status): the one spelling the parser, the
/// property-admission walk and the graph-type body all render.
pub fn invalid_token_name_message(name: &str) -> String {
    format!(
        "42I11: {} is not a valid token name. Token names cannot be empty or contain any null-bytes.",
        crate::quote_message(name)
    )
}
