//! A `time` key holding null on the `datetime` and `localdatetime` component
//! maps: the reference engine raises `Cannot construct time from: NO_VALUE`
//! (`Cannot construct local time from: NO_VALUE` for `localdatetime`, an
//! `ArgumentError`) rather than defaulting the time to midnight. The rule is
//! strictly a present key holding null — an absent `time` key, the other
//! null components and the time-only kinds keep the null-is-absent rule — and
//! `duration({days: null})` keeps naming no unit, the shape both engines
//! already agree on.

use crate::common;

use common::fixtures::connection;
use common::rows::{assert_ce_rejection, assert_ce_rejection_with_params, text};
use common::values::params;
use relate::Value;

const NULL_TIME: &str = "Cannot construct time from: NO_VALUE";
const NULL_LOCAL_TIME: &str = "Cannot construct local time from: NO_VALUE";
const ZONE_BESIDE_FIELDS: &str = "Cannot assign time zone if also assigning other fields.";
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

/// `localdatetime` shares the rule: the literal, an explicitly null-typed
/// `localtime(null)`, a missing property, a component beside the null key
/// and a parameter all raise the one rejection.
#[test]
fn a_null_time_key_on_localdatetime_is_an_argument_error() {
    let mut c = connection();
    for statement in [
        "RETURN localdatetime({date: date('1999-12-31'), time: null}) AS c",
        "RETURN localdatetime({date: date('1999-12-31'), time: localtime(null)}) AS c",
        "RETURN localdatetime({date: date('1999-12-31'), time: null, hour: 10}) AS c",
        "RETURN localdatetime({year: 1999, time: null}) AS c",
        "UNWIND [{}] AS n RETURN localdatetime({date: date('1999-12-31'), time: n.missing}) AS c",
    ] {
        assert_ce_rejection(&mut c, statement, NULL_LOCAL_TIME, "ArgumentError");
    }
    assert_ce_rejection_with_params(
        &mut c,
        "RETURN localdatetime({date: date('1999-12-31'), time: $t}) AS c",
        params(&[("t", Value::Null)]),
        NULL_LOCAL_TIME,
        "ArgumentError",
    );
}

/// The `localdatetime` controls: the absent key keeps the midnight default, a
/// time source keeps its reading, a null component stays ignored, a null-only
/// map names no unit, and a zone beside the null key keeps the zone rule the
/// reference engine reports first.
#[test]
fn localdatetime_controls_are_unchanged() {
    let mut c = connection();
    for (query, expected) in [
        (
            "RETURN toString(localdatetime({date: date('1999-12-31')})) AS c",
            "1999-12-31T00:00:00",
        ),
        (
            "RETURN toString(localdatetime({date: date('1999-12-31'), time: localtime('12:30')})) AS c",
            "1999-12-31T12:30:00",
        ),
        (
            "RETURN toString(localdatetime({year: 1999, month: 12, day: 31, hour: null})) AS c",
            "1999-12-31T00:00:00",
        ),
    ] {
        assert_eq!(text(&mut c, query), expected, "{query}");
    }
    assert_ce_rejection(
        &mut c,
        "RETURN localdatetime({date: date('1999-12-31'), time: null, timezone: '+01:00'}) AS c",
        ZONE_BESIDE_FIELDS,
        "TypeError",
    );
    assert_ce_rejection(
        &mut c,
        "RETURN localdatetime({time: null}) AS c",
        NO_UNIT,
        "ArgumentError",
    );
}

/// The time-only kinds sharing the `time` key keep their answers, and
/// `duration({days: null})` keeps its no-unit rejection.
#[test]
fn time_only_kinds_and_duration_keep_their_answers() {
    let mut c = connection();
    for (query, expected) in [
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
