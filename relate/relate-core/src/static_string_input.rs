//! The builtins whose one STRING parameter the reference engine
//! type-checks during semantic analysis: a statically-known argument of
//! another type (`toUpper(1)`, `lower([1])`, `char_length(1 + 2)`) is the
//! compile-time `SyntaxError` `Type mismatch: expected String but was
//! Integer` (22G03) whether or not a row ever reaches the call, while an
//! argument only a row decides (a property read, a parameter) keeps the
//! runtime type error. Live Neo4j 2026.10.2 answers every spelling here
//! that way — the case-conversion aliases included, under both `CYPHER 5`
//! and `CYPHER 25` — with the one sentence whatever the called spelling.
//!
//! The rows are a live-verified subset of the builtin signature
//! registry's one-`STRING`-parameter rows, pinned to that registry by its
//! drift test — the [`crate::list_returns`] contract: a declared `STRING`
//! parameter alone does not decide the compile-time check (live answers
//! `reverse(1)`, declared `STRING | LIST<ANY>`, only at runtime), so a
//! row joins this table on live evidence, never by derivation.

/// The lower-case names whose single STRING argument is statically typed.
const STATIC_STRING_INPUT: &[&str] = &[
    "char_length",
    "character_length",
    "lower",
    "tolower",
    "toupper",
    "upper",
];

/// Whether a builtin call's one argument is type-checked at compile time
/// against STRING: the front's static argument rule reads this one fact
/// (names arrive lower-cased — the [`crate::builtin_returns_list`]
/// convention).
pub fn has_static_string_input(name: &str) -> bool {
    STATIC_STRING_INPUT.contains(&name)
}

/// The table itself, for the executor registry's drift test — the one
/// reader that pins every row to a registry function whose signature
/// declares exactly one `STRING` parameter.
pub fn static_string_input_names() -> &'static [&'static str] {
    STATIC_STRING_INPUT
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_case_conversion_and_char_length_spellings_are_statically_typed() {
        for name in [
            "toupper",
            "tolower",
            "upper",
            "lower",
            "char_length",
            "character_length",
        ] {
            assert!(has_static_string_input(name), "{name}");
        }
        // The lookup is exact over lower-cased names, and a declared
        // STRING parameter alone does not qualify.
        assert!(!has_static_string_input("toUpper"));
        assert!(!has_static_string_input("reverse"));
        assert!(!has_static_string_input("tostring"));
    }
}
