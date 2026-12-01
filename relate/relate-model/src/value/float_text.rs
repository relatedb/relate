//! The engine's one float-text vocabulary (ADR-0743 item 5): the
//! non-finite spelling table with its parse and render directions, and
//! [`float_text`] — every text form of a float (the `Value`
//! display/literal, the Query API v2 `Float` encoding, EWKT point
//! text, the tagged JSON codec) reads this module, so the spellings
//! cannot drift per site.

/// The three non-finite spellings of the Query API `Float` encoding —
/// the centralized fact [`float_text`] writes and
/// [`parse_non_finite_float_text`] reads back. Exactly these three:
/// the typed-wire decoders tighten to them (ADR-0743 item 5).
const NON_FINITE_FLOAT_TEXT: [(&str, f64); 3] = [
    ("NaN", f64::NAN),
    ("Infinity", f64::INFINITY),
    ("-Infinity", f64::NEG_INFINITY),
];

/// The parse direction of the non-finite spellings: the spelled
/// float, or `None` for any other string (finite spellings are a
/// caller's `str::parse`). The one spelling table every typed-wire
/// float decoder consults.
pub fn parse_non_finite_float_text(s: &str) -> Option<f64> {
    NON_FINITE_FLOAT_TEXT
        .iter()
        .find(|(spelling, _)| *spelling == s)
        .map(|(_, value)| *value)
}

/// The render direction of the non-finite spellings: the text of one
/// non-finite float, or `None` for a finite one — total, so no public
/// panic path sits beside the total renderer [`float_text`]. Every
/// non-finite `f64` is one of the table's three (the invariant the
/// WAL writer's coordinate arm relies on at its already-discriminated
/// call site).
pub fn non_finite_float_text_of(f: f64) -> Option<&'static str> {
    NON_FINITE_FLOAT_TEXT
        .iter()
        // `f == NaN` is false for every NaN, so equality alone picks
        // the two infinities; the NaN pair needs the kind comparison.
        .find(|(_, value)| f == *value || (f.is_nan() && value.is_nan()))
        .map(|(spelling, _)| *spelling)
}

/// The engine's one float rendering policy: `NaN`, `Infinity`, `-Infinity`,
/// otherwise Rust's shortest round-tripping decimal with a `.0` appended when
/// `Display` emits no fractional part (so `1.0` never reads as the integer
/// `1`), never scientific notation. The engine's own text forms — the
/// `relate_core::Value` display/literal, the Query API v2 `Float` encoding and
/// EWKT point text — read this one function. The ADR-0280 JSON wire
/// (`wire::json_f64`, through `CypherValue`'s Display) keeps that ADR's own
/// `Inf`/`-Inf` spelling by decision, so this is not a claim about it.
pub fn float_text(f: f64) -> String {
    if let Some(spelling) = non_finite_float_text_of(f) {
        return spelling.into();
    }
    let mut rendered = format!("{f}");
    if !rendered.contains('.') {
        rendered.push_str(".0");
    }
    rendered
}
