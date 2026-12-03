//! The temporal truncation unit vocabulary: the five truncate builtins
//! accept exactly the reference engine's fourteen unit names, spelled
//! case-sensitively, and reject every other name — `nanosecond` included —
//! with the reference engine's execution failure (`50N00`, `Unsupported
//! unit: <name>`), ahead of the per-kind granularity check. Every
//! expectation is the live Neo4j answer (Enterprise 2026.10.2 over Bolt,
//! probed 2026-12-03, every unit on every builtin, with a value argument
//! and in the one-argument form).

use crate::common;

use common::{connection, refused_literal, text};

/// What a builtin's value carries, and so which units it takes and how its
/// truncation renders.
#[derive(Clone, Copy)]
enum Shape {
    /// A date: date-granularity units and `day`, rendered as the date.
    Date,
    /// A date and a clock: every unit, rendered `<date>T<clock><suffix>`.
    DateTime(&'static str),
    /// A clock: time-granularity units and `day`, rendered
    /// `<clock><suffix>`.
    Time(&'static str),
}

/// Each builtin, a nanosecond-precise argument for it, and its shape.
const BUILTINS: [(&str, &str, Shape); 5] = [
    ("date", "date('2017-11-11')", Shape::Date),
    (
        "localdatetime",
        "localdatetime('2017-11-11T12:31:14.645876123')",
        Shape::DateTime(""),
    ),
    (
        "datetime",
        "datetime('2017-11-11T12:31:14.645876123+01:00')",
        Shape::DateTime("+01:00"),
    ),
    (
        "localtime",
        "localtime('12:31:14.645876123')",
        Shape::Time(""),
    ),
    (
        "time",
        "time('12:31:14.645876123+01:00')",
        Shape::Time("+01:00"),
    ),
];

/// Which side of the date/time split a unit truncates on; `day` is on both.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Granularity {
    Date,
    Day,
    Time,
}

/// Every supported unit with the date and clock parts of
/// `2017-11-11T12:31:14.645876123` truncated to it.
const SUPPORTED: [(&str, &str, &str, Granularity); 14] = [
    ("millennium", "2000-01-01", "00:00:00", Granularity::Date),
    ("century", "2000-01-01", "00:00:00", Granularity::Date),
    ("decade", "2010-01-01", "00:00:00", Granularity::Date),
    ("year", "2017-01-01", "00:00:00", Granularity::Date),
    ("weekYear", "2017-01-02", "00:00:00", Granularity::Date),
    ("quarter", "2017-10-01", "00:00:00", Granularity::Date),
    ("month", "2017-11-01", "00:00:00", Granularity::Date),
    ("week", "2017-11-06", "00:00:00", Granularity::Date),
    ("day", "2017-11-11", "00:00:00", Granularity::Day),
    ("hour", "2017-11-11", "12:00:00", Granularity::Time),
    ("minute", "2017-11-11", "12:31:00", Granularity::Time),
    ("second", "2017-11-11", "12:31:14", Granularity::Time),
    (
        "millisecond",
        "2017-11-11",
        "12:31:14.645",
        Granularity::Time,
    ),
    (
        "microsecond",
        "2017-11-11",
        "12:31:14.645876",
        Granularity::Time,
    ),
];

/// Names outside the vocabulary: the dropped `nanosecond`, case variants of
/// supported names, plurals, an unknown word, and the empty name.
const UNSUPPORTED: [&str; 10] = [
    "nanosecond",
    "NANOSECOND",
    "Nanosecond",
    "weekyear",
    "Year",
    "YEAR",
    "nanoseconds",
    "years",
    "foo",
    "",
];

impl Shape {
    /// Whether the shape takes a unit of `granularity`: a date takes the
    /// date-side units and `day`, a time the time-side units and `day`, a
    /// datetime every unit.
    fn admits(self, granularity: Granularity) -> bool {
        match self {
            Shape::Date => matches!(granularity, Granularity::Date | Granularity::Day),
            Shape::DateTime(_) => true,
            Shape::Time(_) => matches!(granularity, Granularity::Day | Granularity::Time),
        }
    }

    /// The rendering of this shape's argument truncated to the given date
    /// and clock parts.
    fn render(self, date: &str, clock: &str) -> String {
        match self {
            Shape::Date => date.to_string(),
            Shape::DateTime(suffix) => format!("{date}T{clock}{suffix}"),
            Shape::Time(suffix) => format!("{clock}{suffix}"),
        }
    }
}

fn assert_unsupported(c: &mut relate::Connection, query: &str, unit: &str) {
    let error = c
        .query(query)
        .err()
        .unwrap_or_else(|| panic!("{query}: expected the unsupported-unit failure"));
    assert_eq!(
        error.to_string(),
        format!("UnsupportedTemporalUnit: Unsupported unit: {unit}"),
        "{query}"
    );
    let info = relate::error_info(&error);
    assert_eq!(info.gql_status, "50N00", "{query}: {error}");
}

/// Every unsupported name fails the same way on every builtin, with a value
/// and in the one-argument (current-value) form — the unit is refused
/// before the per-kind granularity check, so `date.truncate('nanosecond',
/// …)` is the unsupported-unit failure, not the too-small-unit one.
#[test]
fn unsupported_units_are_the_execution_failure_on_every_builtin() {
    let mut c = connection();
    for (builtin, arg, _) in BUILTINS {
        for unit in UNSUPPORTED {
            assert_unsupported(
                &mut c,
                &format!("RETURN {builtin}.truncate('{unit}', {arg}) AS r"),
                unit,
            );
            assert_unsupported(
                &mut c,
                &format!("RETURN {builtin}.truncate('{unit}') AS r"),
                unit,
            );
        }
    }
    // A fields map does not rescue the unit, and a date-only value under
    // `datetime` reports the unit before the time-based-unit refusal.
    assert_unsupported(
        &mut c,
        "RETURN datetime.truncate('nanosecond', datetime('2017-11-11T12:31:14.645876123Z'), {millisecond: 5}) AS r",
        "nanosecond",
    );
    assert_unsupported(
        &mut c,
        "RETURN datetime.truncate('nanosecond', date('2017-11-11')) AS r",
        "nanosecond",
    );
}

/// The null-value call failure: the reference engine's `Truncate`
/// signature rejection, message and `ProcedureCallFailed`/`42001`
/// classification pinned.
fn assert_truncate_call_failure(c: &mut relate::Connection, query: &str) {
    let error = refused_literal(c, query);
    assert_eq!(
        error.to_string(),
        "ProcedureError: Invalid call signature for Truncate",
        "{query}"
    );
    let info = relate::error_info(&error);
    assert_eq!(
        info.neo4j_code, "Neo.ClientError.Procedure.ProcedureCallFailed",
        "{query}: {error}"
    );
    assert_eq!(info.gql_status, "42001", "{query}: {error}");
}

/// A null value argument is the reference engine's call failure on every
/// builtin — `ProcedureCallFailed` under GQLSTATUS `42001`, the `Truncate`
/// signature name (live Neo4j Enterprise 2026.10.2, probed 2026-12-03) —
/// never a null propagation; a fields map does not rescue it. The
/// signature failure is raised before the procedure body runs, so it
/// precedes unit validation: an unknown unit beside a null value is the
/// same call failure, never the unsupported-unit one.
#[test]
fn null_value_argument_is_the_procedure_call_failure_on_every_builtin() {
    let mut c = connection();
    for (builtin, _, _) in BUILTINS {
        for query in [
            format!("RETURN {builtin}.truncate('day', null) AS r"),
            format!("RETURN {builtin}.truncate('day', null, {{millisecond: 5}}) AS r"),
            format!("RETURN {builtin}.truncate('bogus', null) AS r"),
        ] {
            assert_truncate_call_failure(&mut c, &query);
        }
    }
}

/// The supported units keep truncating exactly as before on every builtin
/// that takes them, and every unit a builtin does not take is still
/// refused with live's TypeError class — so every builtin × unit pairing
/// is accounted for.
#[test]
fn supported_units_truncate_on_every_builtin() {
    let mut c = connection();
    for (builtin, arg, shape) in BUILTINS {
        for (unit, date, clock, granularity) in SUPPORTED {
            let query = format!("RETURN toString({builtin}.truncate('{unit}', {arg})) AS r");
            if shape.admits(granularity) {
                assert_eq!(text(&mut c, &query), shape.render(date, clock), "{query}");
            } else {
                let error = c
                    .query(&query)
                    .err()
                    .unwrap_or_else(|| panic!("{query}: expected the granularity refusal"));
                // Live refuses the pairing as a TypeError (its GQLSTATUS
                // and message are not this family's contract).
                assert_eq!(
                    relate::error_info(&error).neo4j_code,
                    "Neo.ClientError.Statement.TypeError",
                    "{query}: {error}"
                );
            }
        }
    }
}
