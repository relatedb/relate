//! The date half's sign and field-count grammar, as the reference engine
//! reads it: at most one leading sign character before the year (a
//! second — `++2024-01-01`, `+-2024-01-01` — is not a year, where the
//! engine used to read the remainder's own sign), and exactly three dash
//! fields (a fourth — `2024-01-01-05` — has no slot and was silently
//! dropped, the literal answering `2024-01-01`). Both ladders decline the
//! shapes; the far-year datetime spellings reject the same way through
//! the civil wall body; the single-sign and three-field controls keep
//! parsing.

use crate::common;

use common::{connection, err_text, text};

#[test]
fn double_sign_and_fourth_dash_date_fields_error() {
    let mut c = connection();
    for (call, rejection) in [
        (
            "RETURN date('++2024-01-01') AS c",
            "syntax error: Text cannot be parsed to a Date",
        ),
        (
            "RETURN date('+-2024-01-01') AS c",
            "syntax error: Text cannot be parsed to a Date",
        ),
        (
            "RETURN date('2024-01-01-05') AS c",
            "syntax error: Text cannot be parsed to a Date",
        ),
        (
            "RETURN localdatetime('+999999999-01-01-05T12:00') AS c",
            "syntax error: Text cannot be parsed to a LocalDateTime",
        ),
        (
            "RETURN datetime('+999999999-01-01-05T12:00Z') AS c",
            "syntax error: Text cannot be parsed to a DateTime",
        ),
    ] {
        let err = err_text(c.query(call));
        assert_eq!(err, rejection, "{call}: {err}");
    }
    // The single-sign, three-field controls keep parsing.
    for (query, expected) in [
        ("RETURN toString(date('+2024-01-01')) AS c", "2024-01-01"),
        ("RETURN toString(date('-2024-01-01')) AS c", "-2024-01-01"),
        ("RETURN toString(date('+10000-01-01')) AS c", "+10000-01-01"),
        ("RETURN toString(date('2024-01-01')) AS c", "2024-01-01"),
    ] {
        assert_eq!(text(&mut c, query), expected, "{query}");
    }
}
