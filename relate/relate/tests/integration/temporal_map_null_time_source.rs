//! A `time` key holding null on the `datetime` component map: the reference
//! engine raises `Cannot construct time from: NO_VALUE` (an
//! `ArgumentError`) rather than defaulting the time to midnight. The rule is
//! strictly a present key holding null — an absent `time` key, the other
//! null components and the sibling kinds keep the null-is-absent rule — and
//! `duration({days: null})` keeps naming no unit, the shape both engines
//! already agree on.

use crate::common;

use common::fixtures::connection;
use common::rows::{assert_ce_rejection, assert_ce_rejection_with_params, text};
use common::values::params;
use relate::Value;

const NULL_TIME: &str = "Cannot construct time from: NO_VALUE";
const NO_UNIT: &str = "At least one temporal unit must be specified.";

/// The recorded shape and its near neighbours sharing the rule: a date
/// source, a calendar field, a zone override, the epoch form (a far civil
/// instant included) and the clock-reading form all reach the one check.
#[test]
fn a_null_time_key_on_datetime_is_an_argument_error() {
    let mut c = connection();
    for statement in [
        "RETURN datetime({date: date('2024-02-29'), time: null}) AS c",
        "RETURN datetime({year: 2024, time: null}) AS c",
        "RETURN datetime({date: date('2024-02-29'), time: null, timezone: '+01:00'}) AS c",
        "RETURN datetime({epochSeconds: 0, time: null}) AS c",
        "RETURN datetime({epochMillis: 9223372036854775807, time: null}) AS c",
        "RETURN datetime({time: null, timezone: '+01:00'}) AS c",
    ] {
        assert_ce_rejection(&mut c, statement, NULL_TIME, "ArgumentError");
    }
}

/// A null arriving through a parameter is the same rejection as the
/// literal, so the literal fold and the runtime construction agree.
#[test]
fn a_null_time_parameter_is_the_same_rejection() {
    let mut c = connection();
    let statement = "RETURN datetime({date: date('2024-02-29'), time: $t}) AS c";
    assert_ce_rejection_with_params(
        &mut c,
        statement,
        params(&[("t", Value::Null)]),
        NULL_TIME,
        "ArgumentError",
    );
}

/// Regression guards: the absent key keeps the midnight default, a time
/// source keeps its reading, the other null components stay ignored, and a
/// null-only map names no unit before any source is read.
#[test]
fn the_absent_key_and_the_other_null_components_are_unchanged() {
    let mut c = connection();
    for (query, expected) in [
        (
            "RETURN toString(datetime({date: date('2024-02-29')})) AS c",
            "2024-02-29T00:00:00Z",
        ),
        (
            "RETURN toString(datetime({date: date('2024-02-29'), time: localtime('12:30')})) AS c",
            "2024-02-29T12:30:00Z",
        ),
        (
            "RETURN toString(datetime({year: 2024, month: null})) AS c",
            "2024-01-01T00:00:00Z",
        ),
    ] {
        assert_eq!(text(&mut c, query), expected, "{query}");
    }
    let statement = "RETURN datetime({time: null}) AS c";
    assert_ce_rejection(&mut c, statement, NO_UNIT, "ArgumentError");
}

/// The sibling kinds sharing the `time` key keep ignoring its null, and
/// `duration({days: null})` keeps its no-unit rejection.
#[test]
fn sibling_kinds_and_duration_keep_their_answers() {
    let mut c = connection();
    for (query, expected) in [
        (
            "RETURN toString(localdatetime({date: date('2024-02-29'), time: null})) AS c",
            "2024-02-29T00:00:00",
        ),
        (
            "RETURN toString(time({hour: 1, time: null})) AS c",
            "01:00:00Z",
        ),
        (
            "RETURN toString(localtime({hour: 1, time: null})) AS c",
            "01:00:00",
        ),
    ] {
        assert_eq!(text(&mut c, query), expected, "{query}");
    }
    let statement = "RETURN duration({days: null}) AS c";
    assert_ce_rejection(&mut c, statement, NO_UNIT, "ArgumentError");
}
