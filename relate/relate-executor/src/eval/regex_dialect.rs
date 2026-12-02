//! The Java-dialect rewrite behind `=~` and `string.regexReplace`
//! (REL8-2579).
//!
//! The Cypher manual documents `=~` as the Java regular-expression
//! dialect, and the reference engine compiles each pattern with
//! `java.util.regex.Pattern.compile` and no flags. Where the regex crate's
//! defaults differ from Java's, this module is the one place that
//! reconciles them — the cache beside it owns admission, recency and the
//! program budget, never the dialect.

use std::borrow::Cow;

/// Java's ASCII spelling of each class escape, the one table the rewrite
/// below consults. With no flags Java's `\w` is `[a-zA-Z_0-9]` and its
/// `\s` is `[ \t\n\x0B\f\r]` — ASCII, where the regex crate's are
/// Unicode. Each set is spelled as a character class so it reads the same
/// inside a class as outside one, and the space is spelled `\x20` so the
/// set keeps its meaning under an inline `(?x)`, which strips literal
/// whitespace.
///
/// `\b` is absent on purpose: Java's word boundary is Unicode-aware even
/// with the ASCII class escapes, which is what the regex crate already
/// does — rewriting it would introduce a divergence, not remove one.
const ASCII_CLASSES: [(char, &str); 6] = [
    ('w', "[0-9A-Za-z_]"),
    ('W', "[^0-9A-Za-z_]"),
    ('d', "[0-9]"),
    ('D', "[^0-9]"),
    ('s', r"[\x20\t\n\x0B\f\r]"),
    ('S', r"[^\x20\t\n\x0B\f\r]"),
];

/// The ASCII set `\<escaped>` stands for in Java, or `None` when the escape
/// is not one of the class escapes and passes through untouched.
fn ascii_class(escaped: char) -> Option<&'static str> {
    ASCII_CLASSES
        .iter()
        .find(|(spelling, _)| *spelling == escaped)
        .map(|(_, set)| *set)
}

/// A pattern rewritten so the regex crate's class escapes read as Java's:
/// each one becomes the ASCII set [`ASCII_CLASSES`] gives it.
///
/// Everything else is copied verbatim: `.`, negated classes, `\p{…}`,
/// non-ASCII literals and inline flags keep the behavior they have, which
/// is why the class escapes are rewritten one at a time rather than by
/// building the whole pattern without Unicode support — Java's own `.`,
/// negated classes and property classes are Unicode-aware too.
pub(super) fn java_defaults(pattern: &str) -> Cow<'_, str> {
    // Allocated only once a rewrite is due: the overwhelmingly common
    // pattern carries no class escape and is borrowed through.
    let mut rewritten = String::new();
    // How much of `pattern` has been flushed into the rewrite.
    let mut copied = 0;
    let mut cursor = pattern.char_indices().peekable();
    while let Some((at, c)) = cursor.next() {
        if c != '\\' {
            continue;
        }
        // An escape is two characters, consumed together: in `\\w` the
        // `\\` is an escaped backslash and the `w` an ordinary literal.
        let Some(ascii) = cursor.next().and_then(|(_, escaped)| ascii_class(escaped)) else {
            continue;
        };
        rewritten.push_str(&pattern[copied..at]);
        rewritten.push_str(ascii);
        // The cursor already stands past both characters of the escape, so
        // the resume position is read from it rather than recomputed — the
        // one place the replacement and the cursor agree by construction.
        copied = cursor.peek().map_or(pattern.len(), |(next, _)| *next);
    }
    if rewritten.is_empty() {
        return Cow::Borrowed(pattern);
    }
    rewritten.push_str(&pattern[copied..]);
    Cow::Owned(rewritten)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pattern_needing_no_rewrite_is_borrowed_through() {
        assert!(matches!(java_defaults("a.c"), Cow::Borrowed(_)));
        assert!(matches!(java_defaults(r"\\w"), Cow::Borrowed(_)));
        assert!(matches!(java_defaults(""), Cow::Borrowed(_)));
        assert!(matches!(java_defaults(r"\w"), Cow::Owned(_)));
    }

    #[test]
    fn each_class_escape_becomes_its_java_ascii_set() {
        assert_eq!(java_defaults(r"\w+"), "[0-9A-Za-z_]+");
        assert_eq!(java_defaults(r"\W"), "[^0-9A-Za-z_]");
        assert_eq!(java_defaults(r"\d"), "[0-9]");
        assert_eq!(java_defaults(r"\D"), "[^0-9]");
        assert_eq!(java_defaults(r"\s"), r"[\x20\t\n\x0B\f\r]");
        assert_eq!(java_defaults(r"\S"), r"[^\x20\t\n\x0B\f\r]");
        // Inside a class the set splices in place, so the surrounding
        // members and any negation are kept.
        assert_eq!(java_defaults(r"[^\wx]"), "[^[0-9A-Za-z_]x]");
    }

    #[test]
    fn an_escape_that_is_not_a_class_escape_is_left_alone() {
        // `\b`, `\p{…}` and an escaped backslash all pass through; in
        // `\\w` the escape consumes both characters, so the `w` after it
        // is never read as `\w`.
        assert_eq!(java_defaults(r"\b"), r"\b");
        assert_eq!(java_defaults(r"\p{L}"), r"\p{L}");
        assert_eq!(java_defaults(r"\\w"), r"\\w");
        assert_eq!(java_defaults(r"\\\w"), r"\\[0-9A-Za-z_]");
        // A trailing lone backslash is left to the compile, which rejects
        // it as before.
        assert_eq!(java_defaults(r"a\"), r"a\");
        assert_eq!(java_defaults(r"\w\"), r"[0-9A-Za-z_]\");
    }

    #[test]
    fn the_rewrite_repeats_across_one_pattern() {
        assert_eq!(
            java_defaults(r"\w+\s\d"),
            r"[0-9A-Za-z_]+[\x20\t\n\x0B\f\r][0-9]"
        );
        // Non-ASCII text around a rewrite is copied verbatim, byte ranges
        // intact.
        assert_eq!(java_defaults(r"é\wé"), "é[0-9A-Za-z_]é");
        assert_eq!(java_defaults(r"日本\s語"), r"日本[\x20\t\n\x0B\f\r]語");
    }
}
