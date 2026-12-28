//! Shape-only Cypher identifier quoting for display text.
//!
//! This is the lowest shared home of the policy: the parser's generated
//! Cypher and the engine's value rendering both consult it rather than each
//! spelling the backtick escape themselves. It sits in `relate-model`
//! because that is the only crate both `relate-parser` and
//! `relate-core` depend on.

/// True when `name` has the plain ASCII identifier shape
/// `[A-Za-z_][A-Za-z0-9_]*` — the shape-only half of the quoting policy.
///
/// ASCII-only by design, and deliberately narrower than the lexer: unquoted
/// identifiers may use the Unicode 13.0.0 classes (so `café` parses bare,
/// ADR-0182), but rendered text quotes every non-ASCII name. Backticks keep
/// rendered Cypher ASCII — readable by older Relate versions that
/// predate Unicode identifiers, and independent of the pinned Unicode table
/// version — and the quoted form round-trips exactly in every name position,
/// so the narrower gate is a rendering choice, not a dialect claim. The
/// shape is the unquoted-identifier scan narrowed to ASCII
/// (`has_unquoted_identifier_shape` agrees with this gate on every ASCII
/// name), not a second character-class walk.
pub fn has_plain_identifier_shape(name: &str) -> bool {
    name.is_ascii() && has_unquoted_identifier_shape(name)
}

/// Renders `name` in the always-backtick-quoted form: wrapped in backticks
/// with every embedded backtick doubled (the Cypher escape rule), whatever
/// [`has_plain_identifier_shape`] would say. The one spelling of the quoting
/// escape: every caller that needs a forced-quoted name calls it instead of
/// re-spelling the `format!`/`replace`.
pub fn quote_identifier_always(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// Renders `name` for display text: bare when [`has_plain_identifier_shape`]
/// holds, otherwise through [`quote_identifier_always`].
///
/// Display text is not re-parsed as a statement, so it owes no
/// keyword-position guarantee: a keyword spelling such as `when` stays bare
/// here, while generated Cypher that must round-trip as a statement uses the
/// parser's keyword-aware `token::quote_identifier` instead.
pub fn quote_identifier_shaped(name: &str) -> String {
    quote_identifier_when(name, has_plain_identifier_shape)
}

/// True when `name` has the shape an unquoted Cypher identifier may take:
/// the first character passes [`unicode_identifier::is_identifier_start`]
/// and every following one [`unicode_identifier::is_identifier_part`] —
/// the ADR-0182 Unicode 13.0.0 classes the lexer itself applies to a bare
/// name, so `café` and `日本語` hold here while
/// [`has_plain_identifier_shape`] rejects them. The one character-class
/// scan of this module: the plain shape narrows it to ASCII instead of
/// re-spelling the walk.
pub(crate) fn has_unquoted_identifier_shape(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(crate::unicode_identifier::is_identifier_start)
        && chars.all(crate::unicode_identifier::is_identifier_part)
}

/// The one quoting conditional, the gate as its parameter: bare when the
/// gate holds, otherwise [`quote_identifier_always`]. Each public quoting
/// policy below is a one-line binding of its gate onto this arm, so the
/// escape spelling exists once.
fn quote_identifier_when(name: &str, bare: impl Fn(&str) -> bool) -> String {
    if bare(name) {
        name.to_string()
    } else {
        quote_identifier_always(name)
    }
}

/// Renders a map key for value display text — the `toString()` rendering of
/// a map: bare when `has_unquoted_identifier_shape` holds, otherwise
/// through [`quote_identifier_always`].
///
/// The gate is the lexer's own unquoted-identifier shape rather than
/// [`has_plain_identifier_shape`]'s ASCII one because the rendered text
/// must byte-match Neo4j's `toString`, which writes a non-ASCII identifier
/// key bare (`toString({日本語: 2})` is `{日本語: 2}` on Neo4j 2027.01);
/// the ASCII-special shapes — a space, hyphen, digit start, dot — stay
/// backticked, as both engines write them. Generated Cypher and plan text
/// keep [`quote_identifier_shaped`]: they owe older Relate versions ASCII
/// output, a contract value display text never had.
pub fn quote_identifier_unquoted(name: &str) -> String {
    quote_identifier_when(name, has_unquoted_identifier_shape)
}

/// Renders a parameter reference `$name` for text that must stay
/// collision-free across every spelling (plan-cache templates, expression
/// text, plan-node details): the `$` sigil plus the shaped name — bare
/// when [`has_plain_identifier_shape`] holds, otherwise the
/// backtick-quoted form. The domain is names: the empty string is the
/// `$(expr)` dynamic-opener sentinel, never a parameter's name — callers
/// bail on the sentinel before rendering (asserted in debug builds). The
/// gate is the one identifier shape `[A-Za-z_][A-Za-z0-9_]*`, deliberately
/// reused here and therefore narrower than the parameter-name grammar
/// (which also admits a digit start, ADR-0182): a digit-start name
/// over-quotes to `$`1x`` — a conservative render that still round-trips
/// — and a name that is not identifier-shaped at all (a space, an
/// embedded backtick) must quote to re-parse as itself. Two different
/// names never render alike, and one name always re-parses as itself
/// (LABS-1602's backtick-quoted names).
pub fn parameter_reference(name: &str) -> String {
    debug_assert!(
        !name.is_empty(),
        "the empty literal is the `$(expr)` opener sentinel, never a name"
    );
    format!("${}", quote_identifier_shaped(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameter_reference_is_shaped_and_round_trips() {
        // The canonical `$name` render: bare for plain-shaped names, the
        // backtick-quoted form otherwise — so one name always re-parses as
        // itself (the backtick scan decodes the doubled pair) and two
        // different names never render alike.
        assert_eq!(parameter_reference("uid"), "$uid");
        assert_eq!(parameter_reference("p 1"), "$`p 1`");
        assert_eq!(parameter_reference("1x"), "$`1x`");
        assert_eq!(parameter_reference("a`b"), "$`a``b`");
        assert_ne!(parameter_reference("p 1"), parameter_reference("p"));
    }

    #[test]
    fn plain_identifier_shape_is_ascii_only() {
        for bare in ["a", "Person", "_x", "a1", "ship_date"] {
            assert!(has_plain_identifier_shape(bare), "{bare}");
        }
        for quoted in ["", "1a", "a b", "a-b", "café", "we`ird", "a.b"] {
            assert!(!has_plain_identifier_shape(quoted), "{quoted}");
        }
    }

    #[test]
    fn shaped_quoting_leaves_plain_names_bare_and_escapes_the_rest() {
        assert_eq!(quote_identifier_shaped("Person"), "Person");
        assert_eq!(quote_identifier_shaped("first name"), "`first name`");
        assert_eq!(quote_identifier_shaped("we`ird"), "`we``ird`");
        assert_eq!(quote_identifier_always("Person"), "`Person`");
    }

    #[test]
    fn unquoted_shape_admits_the_unicode_identifier_classes() {
        for bare in ["a", "café", "日本語", "Öl", "_x", "a1", "ſ"] {
            assert!(has_unquoted_identifier_shape(bare), "{bare}");
        }
        for quoted in [
            "",
            "1a",
            "a b",
            "a-b",
            "a.b",
            "we`ird",
            // Outside the lexer's unquoted classes: an emoji and a
            // supplementary-plane letter are not BMP identifier characters.
            "a\u{1F600}",
            "\u{1D400}",
        ] {
            assert!(!has_unquoted_identifier_shape(quoted), "{quoted}");
        }
    }

    #[test]
    fn unquoted_quoting_writes_a_unicode_map_key_bare_and_the_rest_backticked() {
        // The toString map-key policy: a Unicode identifier key renders
        // bare (Neo4j 2027.01 writes `{日本語: 2}`), every key the plain
        // shape already backticks still backticks.
        assert_eq!(quote_identifier_unquoted("日本語"), "日本語");
        assert_eq!(quote_identifier_unquoted("café"), "café");
        assert_eq!(quote_identifier_unquoted("a"), "a");
        assert_eq!(quote_identifier_unquoted("first name"), "`first name`");
        assert_eq!(quote_identifier_unquoted("k-1"), "`k-1`");
        assert_eq!(quote_identifier_unquoted("123"), "`123`");
        assert_eq!(quote_identifier_unquoted("a.b"), "`a.b`");
        assert_eq!(quote_identifier_unquoted(""), "``");
    }
}
