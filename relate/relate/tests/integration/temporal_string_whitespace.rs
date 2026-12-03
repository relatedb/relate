//! The whole-string whitespace rule of the temporal constructors' string
//! argument: the ISO grammar admits no surrounding whitespace, where the
//! engine's literal-entry trim used to silently remove it — found by
//! differential testing against the reference engine. Every family that
//! takes a string (`date`, `datetime`, `localdatetime`, `time`,
//! `localtime`, `duration`) now answers the reference engine's own
//! per-kind parse rejection — `Text cannot be parsed to a <Type>` — on
//! either side and on both; the canonical spellings, the map/component
//! forms, and each parser's own interior-whitespace grammar are
//! unchanged.

use crate::common;

use common::{connection, err_text, text};

/// The reported shapes plus the neighborhood: every constructor family
/// that takes a string, a leading space, a trailing one, both at once,
/// and a non-space whitespace glyph — each answers the kind's own
/// rejection with the reference engine's exact spelling.
#[test]
fn padded_temporal_strings_error_per_kind() {
    let mut c = connection();
    for (call, rejection) in [
        (
            "RETURN date(' 2024-02-29') AS c",
            "syntax error: Text cannot be parsed to a Date",
        ),
        (
            "RETURN date('2024-02-29 ') AS c",
            "syntax error: Text cannot be parsed to a Date",
        ),
        (
            "RETURN date(' 2024-02-29 ') AS c",
            "syntax error: Text cannot be parsed to a Date",
        ),
        (
            "RETURN date('\\t2024-02-29') AS c",
            "syntax error: Text cannot be parsed to a Date",
        ),
        (
            "RETURN datetime('2024-02-29 ') AS c",
            "syntax error: Text cannot be parsed to a DateTime",
        ),
        (
            "RETURN datetime(' 2024-02-29T12:00:00Z') AS c",
            "syntax error: Text cannot be parsed to a DateTime",
        ),
        (
            "RETURN localdatetime('2024-02-29 ') AS c",
            "syntax error: Text cannot be parsed to a LocalDateTime",
        ),
        (
            "RETURN localdatetime(' 2024-02-29T12:00:00') AS c",
            "syntax error: Text cannot be parsed to a LocalDateTime",
        ),
        (
            "RETURN time(' 12:00:00') AS c",
            "syntax error: Text cannot be parsed to a Time",
        ),
        (
            "RETURN time('12:00:00 ') AS c",
            "syntax error: Text cannot be parsed to a Time",
        ),
        (
            "RETURN localtime('12:00:00 ') AS c",
            "syntax error: Text cannot be parsed to a LocalTime",
        ),
        (
            "RETURN localtime(' 12:00:00') AS c",
            "syntax error: Text cannot be parsed to a LocalTime",
        ),
        (
            "RETURN duration(' P1D') AS c",
            "semantic error: Text cannot be parsed to a Duration",
        ),
        (
            "RETURN duration('P1D ') AS c",
            "semantic error: Text cannot be parsed to a Duration",
        ),
        (
            "RETURN duration(' P1D ') AS c",
            "semantic error: Text cannot be parsed to a Duration",
        ),
    ] {
        let err = err_text(c.query(call));
        assert_eq!(err, rejection, "{call}: {err}");
    }
}

/// The controls: the canonical spellings keep parsing on every family,
/// the map/component form never sees the rule, and interior whitespace
/// keeps each parser's own grammar exactly as before — the date ladder's
/// between-field reading, the split date part's own trim before the `T`
/// designator, and the duration scanner's strictness.
#[test]
fn canonical_and_interior_temporal_spellings_keep_parsing() {
    let mut c = connection();
    for (query, expected) in [
        ("RETURN toString(date('2024-02-29')) AS c", "2024-02-29"),
        (
            "RETURN toString(datetime('2024-02-29T12:00:00Z')) AS c",
            "2024-02-29T12:00:00Z",
        ),
        (
            "RETURN toString(localdatetime('2024-02-29T12:00:00')) AS c",
            "2024-02-29T12:00:00",
        ),
        (
            "RETURN toString(time('12:00:00+01:00')) AS c",
            "12:00:00+01:00",
        ),
        ("RETURN toString(localtime('12:00:00')) AS c", "12:00:00"),
        ("RETURN toString(duration('P1D')) AS c", "P1D"),
        // The map/component form is not the string form: the rule never
        // reaches it.
        (
            "RETURN toString(date({year: 2024, month: 2, day: 29})) AS c",
            "2024-02-29",
        ),
        // Interior whitespace is the parsers' own grammar, unchanged:
        // the chrono ladder reads a space between fields, and the split
        // date part carries the space before the `T` designator.
        ("RETURN toString(date('2024- 02-29')) AS c", "2024-02-29"),
        (
            "RETURN toString(localdatetime('2024-W09 T12:00')) AS c",
            "2024-02-26T12:00:00",
        ),
        (
            "RETURN toString(datetime('2024-02-29 T12:00')) AS c",
            "2024-02-29T12:00:00Z",
        ),
    ] {
        assert_eq!(text(&mut c, query), expected, "{query}");
    }
    // The duration scanner was always whitespace-strict inside — the one
    // interior shape that rejects, before the rule and after it.
    assert_eq!(
        err_text(c.query("RETURN duration('P 1D') AS c")),
        "semantic error: Text cannot be parsed to a Duration"
    );
}
