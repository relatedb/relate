//! The week and week-date spelling tests: the ISO week forms' year-width
//! rule — the four-digit unsigned year and the signed expanded spelling —
//! and tail grammar — a week of one or two digits, a day-of-week of
//! exactly one — per date-bearing kind (the literal-grammar tests'
//! week-forms home; the calendar spellings' tests live in
//! `tests_parse.rs`). The date-value control rows are shared with the
//! end-to-end layer through `relate_test_support::temporal`'s one table.

use super::*;
use relate_test_support::temporal::WEEK_FORM_DATE_CONTROLS;

/// The week and week-date spellings read the year under the same width
/// rule as the calendar ones: the reference engine's years 0000..=9999
/// carry exactly four digits (live-verified 2026.10.1 — `date('10000-W01')`
/// and `date('999-W01')` answer its unparseable text there, `0999-W01`
/// and the signed spellings `+10000-W01` and `-0001-W01` parse), where
/// this engine's week reader took the unsigned run at any width —
/// `date('10000-W01')` answered `+10000-01-03`, `date('999-W01')`
/// answered `0998-12-31` — and dropped a leading `-` with its split, so
/// every negative week year was unparseable. Every week spelling —
/// dashed and compact, week alone and week-date, on every date-bearing
/// kind — declines the unsigned year that is not four digits; the
/// four-digit years and the signed spellings on either sign — the ones
/// the reference engine also accepts — keep parsing, their date rows
/// read from the one table the end-to-end layer shares.
#[test]
fn an_unsigned_week_year_outside_four_digits_is_unparseable() {
    for (kind, text, rejection) in [
        (
            "date",
            "10000-W01",
            "type error: Text cannot be parsed to a Date",
        ),
        (
            "date",
            "10000-W01-1",
            "type error: Text cannot be parsed to a Date",
        ),
        (
            "date",
            "10000W01",
            "type error: Text cannot be parsed to a Date",
        ),
        (
            "date",
            "10000W011",
            "type error: Text cannot be parsed to a Date",
        ),
        (
            "date",
            "99999-W01",
            "type error: Text cannot be parsed to a Date",
        ),
        (
            "date",
            "999999999W01",
            "type error: Text cannot be parsed to a Date",
        ),
        (
            "date",
            "999-W01",
            "type error: Text cannot be parsed to a Date",
        ),
        (
            "date",
            "999W01",
            "type error: Text cannot be parsed to a Date",
        ),
        (
            "date",
            "99-W01",
            "type error: Text cannot be parsed to a Date",
        ),
        (
            "localdatetime",
            "10000-W01T00:00",
            "type error: Text cannot be parsed to a LocalDateTime",
        ),
        (
            "localdatetime",
            "10000W011T00:00",
            "type error: Text cannot be parsed to a LocalDateTime",
        ),
        (
            "localdatetime",
            "999-W01T00:00",
            "type error: Text cannot be parsed to a LocalDateTime",
        ),
        (
            "datetime",
            "10000-W01T00:00Z",
            "type error: Text cannot be parsed to a DateTime",
        ),
        (
            "datetime",
            "10000W011T00:00[UTC]",
            "type error: Text cannot be parsed to a DateTime",
        ),
        (
            "datetime",
            "999-W01T00:00+01:00",
            "type error: Text cannot be parsed to a DateTime",
        ),
    ] {
        assert_eq!(
            parse_iso(kind, text).unwrap_err().to_string(),
            rejection,
            "{kind}('{text}')"
        );
    }
    // The date-value controls: the one shared table (the same rows the
    // end-to-end layer derives its date controls from). The signed
    // compact week-date spelling `+10000W011` this engine accepts is a
    // separate divergence (the reference engine rejects the sign there)
    // and stays out of these rows.
    for (text, expected) in WEEK_FORM_DATE_CONTROLS {
        assert_eq!(
            parse_iso("date", text).unwrap().iso_string(),
            *expected,
            "date('{text}')"
        );
    }
    // The clock-bearing kinds stay unit-local: their `iso_string`
    // renderings trim the zero clock, where the end-to-end layer's
    // `toString` carries it.
    for (kind, text, expected) in [
        ("localdatetime", "+10000-W01T00:00", "+10000-01-03T00:00"),
        ("localdatetime", "-0001-W01T00:00", "-0001-01-04T00:00"),
        ("datetime", "+10000-W01T00:00Z", "+10000-01-03T00:00Z"),
    ] {
        assert_eq!(
            parse_iso(kind, text).unwrap().iso_string(),
            expected,
            "{kind}('{text}')"
        );
    }
}

/// The week tail's one grammar (live-verified 2026.10.1 — every row the
/// reference engine's own answer): a week of one or two digits —
/// `2026W1` parses as week 1 — plus an optional day-of-week of exactly
/// one digit naming 1-7, the day absent meaning Monday. A three-digit
/// week on the dashed form, a two-digit or unparsable day, a dangling
/// separator and a third field are unparseable there, where this
/// engine's reader misread the undashed three-digit tail as a
/// two-digit week — `date('2026-W011')` answered week 11, and a signed
/// compact week-date read the same way (`date('-999W011')` answered
/// week 11) because the sign doubled as the dashed-separator marker —
/// and silently substituted Monday for every malformed day. The day
/// digit's own range is the reference engine's value rejection (22N11)
/// for `0`, `8` and `9`; this engine answers the same shapes with its
/// unparseable-text rejection. A signed week field (`2026W+1`, which
/// `u32`'s own parse would admit) is unparseable on both engines.
#[test]
fn the_week_tail_is_one_week_and_at_most_one_day_digit() {
    for (kind, text, rejection) in [
        (
            "date",
            "2026-W011",
            "type error: Text cannot be parsed to a Date",
        ),
        (
            "date",
            "2026-W001",
            "type error: Text cannot be parsed to a Date",
        ),
        (
            "date",
            "2026-W01-01",
            "type error: Text cannot be parsed to a Date",
        ),
        (
            "date",
            "2026W0101",
            "type error: Text cannot be parsed to a Date",
        ),
        (
            "date",
            "2026-W01-",
            "type error: Text cannot be parsed to a Date",
        ),
        (
            "date",
            "2026-W01-x",
            "type error: Text cannot be parsed to a Date",
        ),
        (
            "date",
            "2026-W01-1-2",
            "type error: Text cannot be parsed to a Date",
        ),
        // The signed week field: `u32`'s own from_str admits a leading
        // `+`, where the reference engine's grammar reads digit runs
        // only (live 22N36/22007 on both rows).
        (
            "date",
            "2026W+1",
            "type error: Text cannot be parsed to a Date",
        ),
        (
            "date",
            "2026W+12",
            "type error: Text cannot be parsed to a Date",
        ),
        // The day digit's range: the reference engine answers its
        // value rejection (22N11 invalid argument) for 0, 8 and 9;
        // this engine declines the same shapes at the parse.
        (
            "date",
            "2026-W1-8",
            "type error: Text cannot be parsed to a Date",
        ),
        (
            "date",
            "2026-W1-0",
            "type error: Text cannot be parsed to a Date",
        ),
        (
            "date",
            "2026-W01-9",
            "type error: Text cannot be parsed to a Date",
        ),
        (
            "date",
            "2026W018",
            "type error: Text cannot be parsed to a Date",
        ),
        (
            "date",
            "2026W010",
            "type error: Text cannot be parsed to a Date",
        ),
        (
            "localdatetime",
            "2026-W011T00:00",
            "type error: Text cannot be parsed to a LocalDateTime",
        ),
        (
            "localdatetime",
            "2026-W01-8T00:00",
            "type error: Text cannot be parsed to a LocalDateTime",
        ),
    ] {
        assert_eq!(
            parse_iso(kind, text).unwrap_err().to_string(),
            rejection,
            "{kind}('{text}')"
        );
    }
    // The controls, each the reference engine's own answer: the
    // one-digit week on both spellings and alone or with its day, the
    // two-digit week, and the day range's upper edge. The last two
    // rows pin this engine's own correct read of the signed compact
    // week-date — the shape the sign used to misroute into the dashed
    // tail — week 01 day 1, not week 11; the reference engine rejects
    // the sign there, a separate divergence this row keeps honest.
    for (text, expected) in [
        ("2026W1", "2025-12-29"),
        ("2026W2", "2026-01-05"),
        ("2026W12", "2026-03-16"),
        ("2026-W1", "2025-12-29"),
        ("2026-W1-1", "2025-12-29"),
        ("2026-W1-7", "2026-01-04"),
        ("2026-W53-7", "2027-01-03"),
        ("-0001W011", "-0001-01-04"),
        ("-999W011", "-1000-12-29"),
    ] {
        assert_eq!(
            parse_iso("date", text).unwrap().iso_string(),
            expected,
            "date('{text}')"
        );
    }
}
