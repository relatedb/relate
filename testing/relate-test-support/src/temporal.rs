//! Shared temporal fixtures: the DST fall-back overlap pair every
//! distinct/equality test pins (TCK TemporalCompare; ADR-0446), as a
//! [`Value`] constructor for in-engine tests and as Cypher literals for
//! end-to-end ones.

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
/// kinds stay layer-local, their renderings differing by layer.
pub const WEEK_FORM_DATE_CONTROLS: &[(&str, &str)] = &[
    // The four-digit years, every week spelling.
    ("2026-W01", "2025-12-29"),
    ("2026-W01-1", "2025-12-29"),
    ("2026W01", "2025-12-29"),
    ("2026W011", "2025-12-29"),
    ("0999-W01", "0998-12-31"),
    // The signed spellings — the expanded year and the negative year,
    // the reference engine's own answers.
    ("+10000-W01", "+10000-01-03"),
    ("+0999-W01", "0998-12-31"),
    ("+999-W01", "0998-12-31"),
    ("+0999W01", "0998-12-31"),
    ("+999W01", "0998-12-31"),
    ("-0001-W01", "-0001-01-04"),
    ("-999-W01", "-1000-12-29"),
    ("-0001W01", "-0001-01-04"),
    ("-999W01", "-1000-12-29"),
];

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
