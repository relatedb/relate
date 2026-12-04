//! Shared temporal fixtures: the DST fall-back overlap pair every
//! distinct/equality test pins (TCK TemporalCompare; ADR-0446), as a
//! [`Value`] constructor for in-engine tests and as Cypher literals for
//! end-to-end ones, and the shared case tables both test layers derive
//! their rows from (the week-form controls, the designator-edge
//! rejections) so the vocabularies cannot drift between the crates.

use relate_core::{Temporal, Value};

/// The Cypher literal of the first half of the overlap (`+02:00`).
pub const DST_OVERLAP_FIRST: &str = "datetime('2025-10-26T02:30:00+02:00[Europe/Stockholm]')";

/// The Cypher literal of the second half of the overlap (`+01:00`).
pub const DST_OVERLAP_SECOND: &str = "datetime('2025-10-26T02:30:00+01:00[Europe/Stockholm]')";

/// The week-form spellings' date-value control rows (the year-width
/// rule's live-verified answers, 2026.10.1): the week literal's date
/// part and the date it names. One table both test layers derive
/// their date rows from — the parse-level unit layer
/// (`parse_iso`'s `iso_string`, identical to the rendered date) and
/// the end-to-end layer (`toString(date(…))`) — so the case
/// vocabulary cannot drift between the crates; the clock-bearing
/// kinds stay layer-local, their renderings differing by layer. The
/// signed rows are the reference engine's own split grammar: the
/// dashed spelling and the compact week-alone one keep the expanded
/// and the negative year, where the compact week-date spelling (a day
/// digit present) rejects the sign — its rejection vocabulary is
/// [`WEEK_FORM_SIGNED_COMPACT_DATE_REJECTIONS`] beside this table.
pub const WEEK_FORM_DATE_CONTROLS: &[(&str, &str)] = &[
    // The four-digit years, every week spelling.
    ("2026-W01", "2025-12-29"),
    ("2026-W01-1", "2025-12-29"),
    ("2026W01", "2025-12-29"),
    ("2026W011", "2025-12-29"),
    ("0999-W01", "0998-12-31"),
    // The signed spellings the reference engine accepts — the dashed
    // form on either sign, and the compact week-alone form: the
    // expanded year, the negative year, the in-range spelling, and
    // the padded/short pair on both signs.
    ("+2024-W01-1", "2024-01-01"),
    ("+999-W01-1", "0998-12-31"),
    ("+10000-W01", "+10000-01-03"),
    ("+0999-W01", "0998-12-31"),
    ("+999-W01", "0998-12-31"),
    ("+2022W01", "2022-01-03"),
    ("+0999W01", "0998-12-31"),
    ("+999W01", "0998-12-31"),
    ("+10000W01", "+10000-01-03"),
    ("-0001-W01", "-0001-01-04"),
    ("-999-W01", "-1000-12-29"),
    ("-0001W01", "-0001-01-04"),
    ("-999W01", "-1000-12-29"),
    ("-0999W01", "-1000-12-29"),
];

/// The designator- and zone-cut-edge rejection rows: the constructor
/// kind and the temporal literal spelling — whitespace against the
/// date-time designator (either side, either case, both datetime
/// kinds) or against the offset/bracket cut, the reference engine's
/// answers (2026.10.1). One table both test layers derive their rows
/// from — the parse-level unit layer (`type error:` class) and the
/// end-to-end layer (`syntax error:` class) — so the case vocabulary
/// cannot drift between the crates; the acceptance controls stay
/// layer-local, their renderings differing by layer.
pub const DESIGNATOR_EDGE_REJECTIONS: &[(&str, &str)] = &[
    // The designator's sides, either case, both datetime kinds.
    ("localdatetime", "2024-02-29 T10:15"),
    ("localdatetime", "2024-02-29T 10:15"),
    ("localdatetime", "2024-W09 T12:00"),
    ("datetime", "2024-02-29 T10:15Z"),
    ("datetime", "2024-02-29T 10:15Z"),
    ("datetime", "2024-02-29t 10:15z"),
    ("datetime", "2024-02-29\tT10:15Z"),
    // The zone cut's sides: a date-only body's end …
    ("datetime", "2024-02-29 Z"),
    ("datetime", "2024-02-29 +01:00"),
    ("datetime", "2024-02-29 [Europe/Stockholm]"),
    // … and the time part's end, already the time ladder's own
    // too-long rejection before the rule.
    ("datetime", "2024-02-29T10:15 Z"),
    ("datetime", "2024-02-29T10:15 +01:00"),
    ("datetime", "2024-02-29T10:15 [Europe/Stockholm]"),
];

/// The CamelCase type name a [`DESIGNATOR_EDGE_REJECTIONS`] row's kind
/// words its `Text cannot be parsed to a <Type>` tail with — the two
/// datetime kinds the table carries. The unit layer pins the spelling
/// against `TemporalKind::camel_name`, the engine's one vocabulary, so
/// the mapping cannot drift.
pub fn designator_edge_type_name(kind: &str) -> &'static str {
    match kind {
        "localdatetime" => "LocalDateTime",
        "datetime" => "DateTime",
        other => panic!("the designator-edge table carries only the datetime kinds, not {other}"),
    }
}

/// The compact week-date spellings (a day digit present) carrying a
/// signed year, with the kind whose literal answers the rejection —
/// the reference engine rejects the sign on that spelling entirely
/// (live-verified 2026.10.1 and 2026.10.2: `+2026W011`, `+2015W011`,
/// the far `+10000W011` and the negative `-0001W011` all answer its
/// unparseable text there), where the dashed and week-alone
/// spellings the control table carries keep it. One table both test
/// layers derive their rejection rows from, each wording the class
/// its own surface answers: the parse-level unit layer its
/// `type error:` text, the query boundary's folded literal its
/// `syntax error:` one.
pub const WEEK_FORM_SIGNED_COMPACT_DATE_REJECTIONS: &[(&str, &str)] = &[
    ("date", "+2026W011"),
    ("date", "+2015W011"),
    ("date", "-0001W011"),
    ("date", "+10000W011"),
    ("date", "+0999W011"),
    ("date", "-999W011"),
    ("localdatetime", "+2026W011T12:00"),
    ("localdatetime", "-0001W011T12:00"),
    ("datetime", "+2026W011T12:00Z"),
    ("datetime", "-0001W011T12:00+01:00"),
    ("datetime", "+10000W011T12:00[UTC]"),
];

/// The unparseable-text message a
/// [`WEEK_FORM_SIGNED_COMPACT_DATE_REJECTIONS`] row answers with, in
/// the engine's own wording — the one sentence builder itself
/// (`TemporalKind::text_cannot_be_parsed_to`, reached through the
/// constructor vocabulary's own classifier, the same one `parse_iso`
/// reads), so the layers reading the table (the unit layer inside the
/// engine, the end-to-end one here) cannot drift from the engine's
/// own message.
pub fn week_form_rejection_text(kind: &str) -> String {
    relate_core::temporal::constructor_kind(kind)
        .expect("the table's kind spellings are canonical")
        .text_cannot_be_parsed_to()
}

/// One half of the Europe/Stockholm DST fall-back overlap at 2025-10-26
/// 02:30 local: `=` holds between the halves (equal wall clock and zone),
/// yet their UTC instants differ, so they are two grouping keys.
pub fn dst_overlap_half(second: bool) -> Value {
    let local = chrono::NaiveDate::from_ymd_opt(2025, 10, 26)
        .and_then(|d| d.and_hms_opt(2, 30, 0))
        .expect("a valid wall clock");
    let offset = if second { 3600 } else { 7200 };
    Value::Temporal(Temporal::DateTime {
        utc: local - chrono::Duration::seconds(i64::from(offset)),
        offset,
        zone: Some("Europe/Stockholm".to_string()),
    })
}
