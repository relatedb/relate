//! The temporal literal's whitespace rules, the one home of the domain:
//! the whole-string rule (no surrounding whitespace, REL8-2608), the
//! space date-time separator's rejection (REL8-772), each parser's own
//! field-interior grammar, and the designator- and zone-cut-edge rule
//! (REL8-2860) — extracted from `tests_parse.rs` when the domain
//! outgrew that file's own.

use super::test_support::padded_forms;
use super::*;

use relate_test_support::temporal::{designator_edge_type_name, DESIGNATOR_EDGE_REJECTIONS};

/// REL8-772: only `T` separates date from time. A space-separated text
/// is rejected for both datetime kinds with the kind's own rejection
/// text (Neo4j rejects it); the `T` spelling keeps parsing, its value
/// pinned like every sibling loop in this file.
#[test]
fn a_space_separator_is_rejected_for_datetime_kinds() {
    for (kind, camel, iso) in [
        ("datetime", "DateTime", "2024-01-02T03:04:05Z"),
        ("localdatetime", "LocalDateTime", "2024-01-02T03:04:05"),
    ] {
        assert_eq!(
            parse_iso(kind, "2024-01-02 03:04:05")
                .unwrap_err()
                .to_string(),
            format!("type error: Text cannot be parsed to a {camel}"),
            "{kind} accepted a space separator"
        );
        assert_eq!(
            parse_iso(kind, "2024-01-02T03:04:05").unwrap().iso_string(),
            iso,
            "{kind} rejected the T separator"
        );
    }
}

/// REL8-2608: the ISO temporal grammar admits no surrounding whitespace —
/// `date(' 2024-02-29')` used to parse as 2024-02-29 (the literal-entry
/// trim silently removed the space) where the reference engine rejects
/// the text. Every constructor family that takes a string answers the
/// kind's own unparseable-text rejection, on either side, on both, and
/// for every whitespace glyph; the canonical spellings keep parsing, and
/// interior whitespace keeps each parser's own grammar — chrono's
/// between-field leniency, away from the designator and zone edges
/// (the test below declines those) — out of this rule's scope.
#[test]
fn surrounding_whitespace_is_rejected_for_every_temporal_kind() {
    // The unit-level renderings: the clock kinds' rejection is
    // `Error::ty` (the planner's static-construction check re-classes it
    // to the SyntaxError class a literal answers at the query level);
    // the duration family keeps its ArgumentError class everywhere.
    for (kind, sample, rejection) in [
        (
            "date",
            "2024-02-29",
            "type error: Text cannot be parsed to a Date",
        ),
        (
            "datetime",
            "2024-02-29T12:00:00Z",
            "type error: Text cannot be parsed to a DateTime",
        ),
        (
            "localdatetime",
            "2024-02-29T12:00:00",
            "type error: Text cannot be parsed to a LocalDateTime",
        ),
        (
            "time",
            "12:00:00+01:00",
            "type error: Text cannot be parsed to a Time",
        ),
        (
            "localtime",
            "12:00:00",
            "type error: Text cannot be parsed to a LocalTime",
        ),
        (
            "duration",
            "P1D",
            "semantic error: Text cannot be parsed to a Duration",
        ),
    ] {
        for padded in padded_forms(sample) {
            assert_eq!(
                parse_iso(kind, &padded).unwrap_err().to_string(),
                rejection,
                "{kind}('{padded}')"
            );
        }
        // The canonical spelling keeps parsing.
        assert!(parse_iso(kind, sample).is_ok(), "{kind}('{sample}')");
    }
}

/// REL8-2608's scope boundary: interior whitespace is not the
/// whole-string rule's — each parser keeps its own part grammar, exactly
/// as before the rule. The chrono ladder reads a space between fields
/// (`2024- 02-29`, `12: 00`) away from the designator and zone edges
/// (the test below declines those), and the duration scanner was always
/// whitespace-strict (`P 1D` rejected before the rule, and still is).
#[test]
fn interior_whitespace_keeps_each_parsers_own_grammar() {
    assert_eq!(
        parse_iso("date", "2024- 02-29").unwrap().iso_string(),
        "2024-02-29"
    );
    assert_eq!(
        parse_iso("localdatetime", "2024- 02-29T10:15")
            .unwrap()
            .iso_string(),
        "2024-02-29T10:15"
    );
    assert_eq!(
        parse_iso("localtime", "12: 00").unwrap().iso_string(),
        "12:00"
    );
    assert_eq!(
        parse_iso("duration", "P 1D").unwrap_err().to_string(),
        "semantic error: Text cannot be parsed to a Duration"
    );
}

/// Whitespace against the date-time designator or the zone cut is the
/// reference engine's cannot-parse family, where the part trim the
/// date-time split ([`split_date_time`]) replaced silently removed it:
/// before the designator (`…02-29 T10:15`, the trim) or after it
/// (`…T 10:15`, the time ladder's leading-space skip), either separator
/// case, on both datetime kinds; and against the offset/bracket cut
/// that produced the body — a date-only body's end (`…02-29 Z`, the
/// date-only trim) or the time part's end (`…T10:15 Z`, already the
/// time ladder's too-long rejection before the rule). The rows are the
/// one shared table ([`DESIGNATOR_EDGE_REJECTIONS`]) the end-to-end
/// layer derives its rows from too; the time-bearing acceptance
/// controls stay layer-local. The shared table's type-name spelling is
/// pinned against the engine's own kind vocabulary here.
#[test]
fn whitespace_at_the_designator_and_zone_cut_edges_is_unparseable() {
    for (kind, text) in DESIGNATOR_EDGE_REJECTIONS {
        // The shared tail spelling agrees with the engine's one
        // vocabulary — the fact both layers word their rows from.
        assert_eq!(
            designator_edge_type_name(kind),
            TemporalKind::from_name(kind)
                .expect("the table's kind names are the engine's own")
                .camel_name(),
            "{kind}"
        );
        assert_eq!(
            parse_iso(kind, text).unwrap_err().to_string(),
            format!(
                "type error: Text cannot be parsed to a {}",
                designator_edge_type_name(kind)
            ),
            "{kind}('{text}')"
        );
    }
    // The controls: the time-bearing shapes without the whitespace keep
    // parsing. (The date-only body's zone spellings — `2024-02-29Z` and
    // siblings — are the date-only guard's own rejection on main, not
    // this rule's controls.)
    for (kind, text, iso) in [
        ("localdatetime", "2024-02-29T10:15", "2024-02-29T10:15"),
        ("localdatetime", "2024-W09T12:00", "2024-02-26T12:00"),
        ("datetime", "2024-02-29T10:15Z", "2024-02-29T10:15Z"),
    ] {
        assert_eq!(
            parse_iso(kind, text).unwrap().iso_string(),
            iso,
            "{kind}('{text}')"
        );
    }
}
