//! Parsing of temporal values: ISO-8601 forms, CIP-228 patterns, and durations.

use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime, Weekday};

use crate::{Error, Result, Value};

use super::arith::days_in_month;
use super::clock::ClockKind;
use super::construct::date_from_week;
use super::constructor_name::constructor_kind;
use super::duration::parse_duration_iso;
use super::duration_pattern::parse_duration_pattern;
use super::field::first_month_of_quarter;
use super::pattern::{invalid_value, parse_instant_pattern};
use super::rejection::{checked_clock, unparseable_temporal_text};
use super::zone::{is_zone_name_text, parse_offset, ZONE_DESIGNATOR_SPELLINGS};
use super::zoned::ZoneTailRule;
use super::{decimal_comma_as_dot, range_err, weekday_from_i, Temporal, TemporalKind};

pub fn parse_iso(kind: &str, s: &str) -> Result<Temporal> {
    // The one kind classification: the constructor vocabulary's own
    // table ([`constructor_kind`] — case-insensitive over the alias
    // spellings, the same classifier every constructor-name reader
    // uses); its `None` is the unknown-kind rejection. The whitespace
    // rule and the arms below read this one classification — no second
    // table over the kind vocabulary exists here.
    let Some(known) = constructor_kind(kind) else {
        return Err(Error::ty(format!("unknown temporal kind {kind}")));
    };
    parse_iso_typed(known, s, ZoneTailRule::Reject, YearRule::Strict)
}

/// The value-decode entry (the WAL's tagged-JSON value form, the Query
/// API v2 typed-value codec): [`parse_iso`]'s grammar on the codec's
/// already-typed kind, but a decoded zone id is never re-rejected and a
/// decoded year is never re-width-capped — the decode replays what a
/// write seam or a peer engine already accepted, it is not the Cypher
/// literal's acceptance gate (the width cap is the literal's; the
/// stored model's civil fields are `i64`, and an older engine parsed
/// and WAL-persisted years the cap now declines, so the decode seam
/// reads them back under [`YearRule::Replay`]).
pub fn parse_stored_iso(kind: TemporalKind, s: &str) -> Result<Temporal> {
    parse_iso_typed(kind, s, ZoneTailRule::Admit, YearRule::Replay)
}

/// Whether whitespace sits at either end of a text — the one
/// edge-whitespace predicate both whitespace rules read: the
/// whole-string rule at the funnel's entry ([`parse_iso_typed`], a
/// literal or decoded text carrying surrounding whitespace) and the
/// date-time split's per-part edge rule ([`split_date_time`], a part
/// touching whitespace against the designator or the zone cut), so the
/// two rules cannot drift apart on what counts as edge whitespace.
fn edge_whitespace(s: &str) -> bool {
    s.starts_with(char::is_whitespace) || s.ends_with(char::is_whitespace)
}

fn parse_iso_typed(
    kind: TemporalKind,
    s: &str,
    zone_tail: ZoneTailRule,
    year_rule: YearRule,
) -> Result<Temporal> {
    // The one whole-string whitespace rule, in the classified kind's
    // own spelling, read by both seams this funnel serves: the ISO
    // temporal grammar admits no surrounding whitespace, where the
    // entry trim this replaces silently removed it — the reference
    // engine rejects `date(' 2024-02-29')` as unparseable text of the
    // kind, on either side and on both — and the decode seam
    // ([`parse_stored_iso`]) replays canonical forms, which never carry
    // it, so the rule declines nothing a write seam or a peer engine
    // accepted. The predicate is the one edge-whitespace policy
    // ([`edge_whitespace`]) the date-time split's per-part rule shares.
    // Interior whitespace is not this rule's: away from the designator
    // and zone edges ([`split_date_time`]'s decline, under the same
    // replay reasoning) each parser keeps its own part grammar
    // (chrono's between-field leniency).
    if edge_whitespace(s) {
        return Err(unparseable_temporal_text(kind));
    }
    match kind {
        TemporalKind::Date => parse_date_str(s, year_rule),
        TemporalKind::LocalTime => parse_local_time(s),
        TemporalKind::Time => parse_zoned_time(s),
        TemporalKind::LocalDateTime => parse_localdatetime_str(s, year_rule),
        TemporalKind::DateTime => super::zoned::parse_zoned_dt(s, zone_tail, year_rule),
        TemporalKind::Duration => parse_duration_iso(s),
    }
}

/// Whether a `-` split is a compact time's offset rather than part of its
/// fraction: the body is a digits-and-separator run under
/// [`decimal_comma_as_dot`], and the tail is a non-empty offset by the one
/// grammar [`zone::parse_offset`] owns — so the offset spelling set has
/// exactly one owner, in prose as well as in code.
fn compact_time_offset(body: &str, off: &str) -> bool {
    // The offset half reads the one grammar `zone::parse_offset` owns —
    // a second offset spelling here could disagree with the parser that
    // consumes the split (an empty tail is not an offset: the grammar
    // reads it as zero, this predicate must not).
    decimal_comma_as_dot(body)
        .chars()
        .all(|c| c.is_ascii_digit() || c == '.')
        && !off.is_empty()
        && parse_offset(off).is_ok()
}

/// The time kinds' one funnel: the decode, the kind's own
/// unparseable-text rejection, and the one classify→error step
/// ([`checked_clock`] — the leap second first, then the
/// seconds-fraction budget) — the one owner both time-kind parses
/// call, so neither policy can drift between them. The text a time
/// kind's parse hands the step is already the time part (a time-of-day
/// body carries no separator), so no split precedes the check. The
/// datetime kinds never pass through here: their bodies hand the
/// decoded clock to the wall seam ([`parse_wall`]), where the same
/// step answers for them.
fn time_component(kind: TemporalKind, text: &str) -> Result<NaiveTime> {
    let time = decode_time_of_day(text).ok_or_else(|| unparseable_temporal_text(kind))?;
    checked_clock(kind, time, text)
}

/// The ISO 8601 `T` designator a time-kind literal may carry, stripped
/// at the kind's own parser before the offset split and the time-of-day
/// ladder read the text. The accepted spellings are the kind's own row
/// ([`TemporalKind::designator_spellings`]), so the parser names its
/// kind once and the charset cannot drift from it. One strip per kind,
/// so neither the split nor the ladder re-reads the designator, and a
/// datetime body's `T`-split time part (never prefixed) is untouched.
fn strip_time_designator(s: &str, kind: TemporalKind) -> &str {
    s.strip_prefix(kind.designator_spellings()).unwrap_or(s)
}

/// A zoned literal split at its bracket: the core before it and the
/// bracket's content when one is present — the one split the datetime
/// and time literals share, beside the offset splits. The reference
/// engine matches the whole text, so a bracket the text does not close
/// exactly once at its end (`[UTC`, `[UTC]]`, `[UTC]x`, `[[UTC]`) is the
/// kind's unparseable-text rejection.
pub(super) fn split_bracket(s: &str, kind: TemporalKind) -> Result<(&str, Option<&str>)> {
    let Some((core, rest)) = s.split_once('[') else {
        return Ok((s, None));
    };
    rest.strip_suffix(']')
        .filter(|zone| !zone.contains(['[', ']']))
        .map(|zone| (core, Some(zone)))
        .ok_or_else(|| unparseable_temporal_text(kind))
}

/// The whole-text match's zone-name half: a bracket outside the
/// zone-name character grammar (a colon, as in `[+02:00]`) is the
/// kind's unparseable-text rejection before the zone is ever read — the
/// one gate the datetime and time literals share.
pub(super) fn ensure_zone_name_text(zone: &str, kind: TemporalKind) -> Result<()> {
    if is_zone_name_text(zone) {
        Ok(())
    } else {
        Err(unparseable_temporal_text(kind))
    }
}

/// A `time` literal: the bracketed-zone rejection and the offset split
/// are the kind's whole grammar — a literal carrying no offset marker
/// reads as the offset-zero wall clock. A `time` literal has no date, so
/// a bracketed zone name is not assignable to it; the reference engine
/// rejects the literal rather than dropping the zone.
fn parse_zoned_time(s: &str) -> Result<Temporal> {
    if let Some(bracket) = split_bracket(s, TemporalKind::Time)?.1 {
        // A bracket outside the zone-name grammar (`[+02:00]`) is the
        // unparseable `time` text, not the named-zone refusal.
        ensure_zone_name_text(bracket, TemporalKind::Time)?;
        return Err(Error::argument_error(
            "Using a named time zone is not valid for a time without a date.",
        ));
    }
    let (body, off) = split_time_offset(strip_time_designator(s, TemporalKind::Time));
    let time = time_component(TemporalKind::Time, body)?;
    let offset = off.map(parse_offset).transpose()?.unwrap_or(0);
    Ok(Temporal::Time { time, offset })
}

/// A `localtime` literal: the time kinds' funnel in the local kind's own
/// spelling. One arm and one parser per time kind: a `localtime` literal
/// never carries an offset, and its own parser says so with the kind's
/// unparseable-text rejection, rather than the kind falling out of a
/// shared guard into the unknown-kind arm.
fn parse_local_time(s: &str) -> Result<Temporal> {
    Ok(Temporal::LocalTime(time_component(
        TemporalKind::LocalTime,
        strip_time_designator(s, TemporalKind::LocalTime),
    )?))
}

pub fn parse_pattern(kind: &str, value: &str, pattern: &str) -> Result<Temporal> {
    if value.is_empty() || pattern.is_empty() {
        return Err(invalid_value("empty temporal value or pattern"));
    }
    if kind == "duration" {
        return parse_duration_pattern(value, pattern);
    }
    let kind = ClockKind::from_name(kind)
        .ok_or_else(|| invalid_value(format!("unknown temporal kind {kind}")))?;
    parse_instant_pattern(kind, value, pattern)
}

/// Chrono's minimum representable year — one bound of the pair
/// [`in_chrono_year_range`] compares against and the far-year
/// named-zone rejection's message names. (A `const` cannot read
/// chrono's bound — `year()` is not const — so the one home is this
/// fn pair, and no reader re-derives the pair from `NaiveDate`.)
pub(super) fn chrono_year_min() -> i32 {
    NaiveDate::MIN.year()
}

/// Chrono's maximum representable year — the pair's other bound.
pub(super) fn chrono_year_max() -> i32 {
    NaiveDate::MAX.year()
}

/// Whether `year` is inside chrono's `NaiveDate` range — the one statement
/// of the chrono/civil representation split, consulted by the date parse,
/// the far-year body parse, and the named-zone rejection's bounds.
fn in_chrono_year_range(year: i64) -> bool {
    (i64::from(chrono_year_min())..=i64::from(chrono_year_max())).contains(&year)
}

/// The seam a year field is admitted for — the one policy dimension
/// the year admission carries, threaded from the entry the way the
/// zoned literal's [`ZoneTailRule`] is. The literal seam applies the
/// reference engine's widths ([`YearRule::Strict`]); the stored-decode
/// seam replays any year a write seam or a peer engine already
/// accepted ([`YearRule::Replay`]) — the widths are the literal's gate,
/// not the stored model's bound.
#[derive(Clone, Copy)]
pub(super) enum YearRule {
    /// The reference engine's year-field widths: a signed year is the
    /// sign plus one to nine digits, an unsigned one exactly four.
    Strict,
    /// Any well-formed year the stored model can hold: the sign and
    /// digit grammar ([`admissible_year`]'s parse) still applies, the
    /// widths do not — an older engine could have parsed and persisted
    /// any year the digits named.
    Replay,
}

/// The one year-field admission — width and value together, so a field
/// that passes one test never waits on another for its decline:
/// signed is ISO 8601's expanded spelling — the sign is the marker,
/// one to nine digits behind it, leading zeros included
/// (`+999-01-01`, `-500-01-01`, `+0010000-01-01` is +10000) — and
/// unsigned is exactly four digits, the reference engine's own year
/// rule (its manual's years 0000..=9999 carry four digits, so
/// `999-01-01` is as unparseable there as `10000-01-01` is). The
/// nine-digit cap is the reference engine's year-field bound too
/// (live-verified 2026.10.1: `+999999999-01-01` parses there, while
/// `+1000000000-01-01` and the zero-padded `+0999999999-01-01` — ten
/// digits for an in-range value — are unparseable text, so the cap
/// counts digits, not value), and it is what keeps the far-year civil
/// body inside ±999999999. The decimal parse inside the admission owns
/// the sign-and-digits grammar — at most one leading sign, digits
/// after (`++2024-01-01`, `-+2024-01-01` and `+abc-01-01` are not
/// years) — so a width-passing field that names no number declines
/// here. The one rule both year readers state — inside
/// [`parse_dashed_calendar`] for both of its grammars, and inside
/// [`parse_week_date`] for the week spellings; the seam's
/// [`YearRule`] widens or keeps the widths.
fn admissible_year(field: &str, rule: YearRule) -> Option<i64> {
    // The sign is one byte, so one to nine digits behind it is a field
    // of two to ten; an unsigned year is exactly its four digits.
    // Everything else — the sign grammar, the digits, the value — is
    // the parse's, reading the field whole. The replay seam keeps the
    // parse and drops the widths.
    let width = if field.starts_with(['+', '-']) {
        matches!(rule, YearRule::Replay) || (2..=10).contains(&field.len())
    } else {
        matches!(rule, YearRule::Replay) || field.len() == 4
    };
    width.then(|| field.parse().ok()).flatten()
}

/// The field grammar a dashed calendar spelling reads under — the two
/// policies its two readers genuinely differ on, and only those: each
/// month and day field's leading-whitespace tolerance and digit width.
/// Both grammars read digit runs — a `+`-prefixed field is a month or a
/// day in neither (`2024-+1-01` declines under both, as it does in the
/// reference engine; `u32`'s own from_str would admit one, so the
/// strict arm spells its digit test instead of inheriting it).
/// `Strict` is the civil walk's whole-segment run (any digit width, no
/// whitespace — `2024-001-001` and `2024-012-01` are values);
/// `Lenient` is chrono's numeric field (optional leading whitespace,
/// one or two digits, nothing after — `2024- 02-29` parses and
/// `2024-001-001` does not).
#[derive(Clone, Copy)]
enum FieldGrammar {
    Strict,
    Lenient,
}

/// One month or day field of a dashed calendar spelling, read under the
/// caller's [`FieldGrammar`] — the one field parse; the grammar is the
/// only difference between the readers, and the digit set is not a
/// difference: both arms read ASCII digits only.
fn dashed_field(segment: &str, grammar: FieldGrammar) -> Option<u32> {
    match grammar {
        // The civil walk's whole-segment read: a digit run of any
        // width, the parse itself only the overflow check.
        FieldGrammar::Strict => segment
            .bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| segment.parse().ok())
            .flatten(),
        // Chrono's numeric field: leading whitespace skipped (any of
        // `str::trim_start`'s set, as chrono's parser skips), one or
        // two digits, the segment consumed whole.
        FieldGrammar::Lenient => {
            let body = segment.trim_start();
            let digits = body.bytes().take_while(u8::is_ascii_digit).count();
            (digits == body.len() && (1..=2).contains(&digits))
                .then(|| body.parse().ok())
                .flatten()
        }
    }
}

/// The dashed calendar spelling's one reader — the skeleton the civil
/// walk and the dashed calendar row of [`DATE_FORMS`] share, their one
/// difference named as the grammar argument. The fields read
/// right-to-left, the year last: the year admission
/// ([`admissible_year`]) owns the whole year field — its width and its
/// sign-and-digits grammar (at most one leading sign, digits after —
/// `++2024-01-01` and `-+2024-01-01` are not years) — the three-part
/// split owns the field count (a fourth dash field joins the year
/// part, which then cannot parse — `2024-01-01-05` has no slot), the
/// same three-field rule [`parse_duration_date`] carries, and the year
/// part is the split's leftmost segment, leading sign included — the
/// expanded spelling `-999-01-01`'s year part is `-999`. An unsigned
/// year is exactly four digits and a signed one at most nine digits
/// behind its sign — [`admissible_year`]'s widths under the literal
/// seam's [`YearRule::Strict`], stated once for both grammars: a year
/// past 9999 is ISO 8601's expanded form, which carries its sign
/// (`+10000-01-01`, never `+1000000000-01-01`), and a year under four
/// digits is no four-digit year at all. The part this reader sees is
/// the one split's ([`split_date_time`]'s) date part, its edges already
/// declined there; the whole-literal entry has no surrounding
/// whitespace ([`parse_iso`]'s rule rejected it).
fn parse_dashed_calendar(
    s: &str,
    grammar: FieldGrammar,
    year_rule: YearRule,
) -> Option<(i64, u32, u32)> {
    let mut parts = s.rsplitn(3, '-');
    let day = dashed_field(parts.next()?, grammar)?;
    let month = dashed_field(parts.next()?, grammar)?;
    let year = admissible_year(parts.next()?, year_rule)?;
    Some((year, month, day))
}

/// The ISO quarter date form `YYYYQn` — the first day of that quarter,
/// as a built date (the fall-through family's contract, like
/// [`parse_week_date`] beside it). Live-verified contract (2026.10.1): a
/// leading `+` is optional (the caller strips it), the year is exactly
/// four unsigned digits, `Q` is uppercase and the quarter 1-4 — lowercase
/// `q`, short years and `-` signs are rejections, never quarter
/// spellings. The month is [`first_month_of_quarter`], the field
/// module's one derivation of the quarter→month relation.
fn quarter_date(t: &str) -> Option<NaiveDate> {
    let b: &[u8; 6] = t.as_bytes().try_into().ok()?;
    match *b {
        // The guard proves the four year digits, so the year reads
        // straight off them — no second (infallible) parse to keep in
        // step with the pattern.
        [a, b_, c, d, b'Q', q @ b'1'..=b'4'] if [a, b_, c, d].iter().all(u8::is_ascii_digit) => {
            let year = i32::from(a - b'0') * 1000
                + i32::from(b_ - b'0') * 100
                + i32::from(c - b'0') * 10
                + i32::from(d - b'0');
            let month = first_month_of_quarter(u32::from(q - b'0'))
                .expect("the byte pattern bounds the quarter to 1..=4");
            NaiveDate::from_ymd_opt(year, month, 1)
        }
        _ => None,
    }
}

fn parse_date_str(s: &str, year_rule: YearRule) -> Result<Temporal> {
    // The one date decoder's split, dispatched: chrono's representation
    // inside the range, the civil fields outside it; a decline hands the
    // literal to the flexible ladder, which tries the written spelling
    // and its `+`-stripped twin itself.
    match decode_strict_date(s, year_rule)? {
        Some(DecodedDate::Chrono(date)) => Ok(Temporal::Date(date)),
        Some(DecodedDate::Civil { year, month, day }) => {
            Ok(Temporal::CivilDate { year, month, day })
        }
        None => parse_date_flexible(s)
            .map(Temporal::Date)
            .ok_or_else(|| unparseable_temporal_text(TemporalKind::Date)),
    }
}

/// Whether `(year, month, day)` names a proleptic-Gregorian calendar date
/// for any `i64` year — the check chrono cannot make outside its own range.
fn is_civil_date(year: i64, month: u32, day: u32) -> bool {
    days_in_month(year, month).is_some_and(|length| (1..=length).contains(&day))
}

/// The date part a strict dashed read decodes to — the date analogue of
/// [`Wall`]: chrono's representation for a year inside its range, the
/// civil fields for one outside it (ADR-0683's chrono-then-civil
/// ladder, the date half of it). One decoder answers the range and
/// calendar checks for both of its consumers — [`parse_date_str`]
/// dispatches on the variant, [`civil_wall`] claims only the civil arm —
/// so the split is stated once.
enum DecodedDate {
    Chrono(NaiveDate),
    Civil { year: i64, month: u32, day: u32 },
}

/// Decode a dashed calendar date under the strict grammar into the one
/// representation its year picks, the calendar checked on both sides of
/// the range: inside it [`NaiveDate::from_ymd_opt`] is the calendar,
/// and outside it [`is_civil_date`] is (the check chrono cannot make
/// for an `i64` year) — each refusal the one typed `invalid date`
/// rejection naming the text. `Ok(None)` is the declined read (no
/// dashed spelling), which each consumer answers its own way: the
/// flexible ladder, or the civil fallback's decline. The caller's
/// [`YearRule`] is the seam's: the literal keeps the reference's
/// widths, the stored decode replays any persisted year.
fn decode_strict_date(s: &str, year_rule: YearRule) -> Result<Option<DecodedDate>> {
    let Some((year, month, day)) = parse_dashed_calendar(s, FieldGrammar::Strict, year_rule) else {
        return Ok(None);
    };
    if in_chrono_year_range(year) {
        let date =
            NaiveDate::from_ymd_opt(i32::try_from(year).map_err(|_| range_err())?, month, day)
                .ok_or_else(|| Error::ty(format!("invalid date '{s}'")))?;
        return Ok(Some(DecodedDate::Chrono(date)));
    }
    if !is_civil_date(year, month, day) {
        return Err(Error::ty(format!("invalid date '{s}'")));
    }
    Ok(Some(DecodedDate::Civil { year, month, day }))
}

/// `date(s)` for the exact padded-ISO calendar form `YYYY-MM-DD` —
/// ASCII digits in the year, month and day slots, dashes in the fixed
/// separators — as [`parse_date_str`] builds it, without the
/// split-and-parse walk. `None` for any other shape or for an impossible
/// calendar date: the caller then constructs through the general policy
/// (and reports its typed error). The per-row scan path reads stored
/// padded-ISO birthdays this way; the mirrored reading is pinned by a
/// differential test against `parse_date_str`.
pub fn padded_iso_date_value(s: &str) -> Option<Value> {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let digits = |slot: &[u8]| slot.iter().all(u8::is_ascii_digit);
    if !(digits(&b[..4]) && digits(&b[5..7]) && digits(&b[8..])) {
        return None;
    }
    let year: i32 = s[..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..].parse().ok()?;
    NaiveDate::from_ymd_opt(year, month, day).map(|d| Value::Temporal(Temporal::Date(d)))
}

/// The dashed ISO calendar row of [`DATE_FORMS`]: the one dashed reader
/// ([`parse_dashed_calendar`]) under the lenient field grammar, the
/// year-width rule shared with the civil walk inside the reader —
/// chrono's `%Y` scans one to four unsigned digits, so without the rule
/// the row would read `999-01-01` as year 999, where the reference
/// engine's four-digit year rejects the text. The reader is shared with
/// the walk; the grammar is not — the lenient one is this row's own
/// pinned part grammar (chrono's between-field whitespace tolerance
/// `2024- 02-29`, the one-or-two-digit widths `2024-1-1` the reference
/// engine also accepts, the three-digit fields `2024-001-001` declined),
/// where the walk's strict one is its (any digit width, no whitespace).
fn dashed_calendar_date(t: &str) -> Option<NaiveDate> {
    // The ladder row is the literal's: the strict year widths — the
    // stored decode never reaches the flexible ladder (a stored value
    // spells the canonical dashed form the civil walk reads).
    let (year, month, day) = parse_dashed_calendar(t, FieldGrammar::Lenient, YearRule::Strict)?;
    NaiveDate::from_ymd_opt(i32::try_from(year).ok()?, month, day)
}

/// The date-part spellings `parse_date_flexible` accepts, in try order:
/// the quarter form, the dashed and compact ISO calendars, the year-month,
/// compact year-month and year-alone completions, then the week and
/// ordinal forms. One entry per spelling — adding one is a row, not a
/// branch in the chain.
const DATE_FORMS: &[fn(&str) -> Option<NaiveDate>] = &[
    quarter_date,
    dashed_calendar_date,
    |t| NaiveDate::parse_from_str(t, "%Y%m%d").ok(),
    |t| {
        (t.len() == 7 && t.as_bytes().get(4) == Some(&b'-'))
            .then(|| NaiveDate::from_ymd_opt(t[..4].parse().ok()?, t[5..].parse().ok()?, 1))
            .flatten()
    },
    |t| {
        (t.len() == 6 && t.chars().all(|c| c.is_ascii_digit()))
            .then(|| NaiveDate::parse_from_str(&format!("{t}01"), "%Y%m%d").ok())
            .flatten()
    },
    |t| {
        (t.len() == 4 && t.chars().all(|c| c.is_ascii_digit()))
            .then(|| NaiveDate::from_ymd_opt(t.parse().ok()?, 1, 1))
            .flatten()
    },
    parse_week_date,
    parse_ordinal_date,
];

fn parse_date_flexible(s: &str) -> Option<NaiveDate> {
    // The two spellings: chrono's `%Y` scans a signed year's digits
    // without a width cap and an unsigned one at four digits or fewer,
    // so a year outside 0000..=9999 needs its `+` and a year under
    // four digits is declined by the dashed row's own width rule
    // ([`dashed_calendar_date`]) before chrono can read it — the
    // written spelling first, then the `+`-stripped twin the compact
    // and quarter rows expect. The twin is the written spelling's own
    // single `+`, taken only while a digit follows it, so a second
    // sign character (`++2024-01-01`, `+-2024-01-01`) never reaches a
    // ladder row that would read the remainder's sign. The part this
    // ladder sees is the one split's ([`split_date_time`]'s) date part,
    // its edges already declined there; the whole-literal entry has no
    // surrounding whitespace ([`parse_iso`]'s rule rejected it).
    let stripped = s
        .strip_prefix('+')
        .filter(|rest| rest.as_bytes().first().is_some_and(u8::is_ascii_digit));
    [Some(s), stripped]
        .into_iter()
        .flatten()
        .find_map(|t| DATE_FORMS.iter().find_map(|form| form(t)))
}

/// The week and week-date rows of [`DATE_FORMS`]: the ISO week
/// spellings — dashed `YYYY-Www[-D]`, compact `YYYYWww[D]` — under the
/// reference engine's own tail grammar (live-verified 2026.10.1): a
/// week of one or two digits, a day-of-week of exactly one digit
/// naming 1-7, the day absent meaning Monday. The spelling rides the
/// split the year part is read from: a trailing `-` on the year
/// segment is the dashed form's own separator, consumed there, and its
/// absence is the compact form — a leading sign is part of the year in
/// either, never the marker (a signed compact week-date `-999W011` is
/// the compact spelling reading week 01 day 1, not a dashed one
/// misreading the tail as a two-digit week). The year part then
/// reaches the one admission, [`admissible_year`], in the same
/// sign-bearing shape [`parse_dashed_calendar`]'s leftmost segment
/// does — the literal seam's [`YearRule::Strict`] widths, this row the
/// literal's as every ladder row is (the stored decode never reaches
/// the week row: a stored value spells the canonical dashed form the
/// civil walk reads): unsigned exactly four digits, a signed year the
/// sign plus one to nine — the reference engine's own year rule, week
/// spellings included (live-verified 2026.10.1: it answers its
/// unparseable-text rejection for `10000-W01`, `999-W01` and the
/// ten-digit zero-padded `+0000002024-W01-1`, while `0999-W01`, the
/// one-digit week `2026W1`, and the signed spellings `+10000-W01`,
/// `-0001-W01`, `+2024-W01-1` and the short `+999-W01-1` — the latter
/// to 0998-12-31, week one of an ISO year that begins the previous
/// December — parse) — where the reader this row replaces took the
/// unsigned run at any width and dropped a leading `-` with its split.
fn parse_week_date(s: &str) -> Option<NaiveDate> {
    let (year_segment, tail) = s.split_once('W')?;
    let (year_part, dashed) = match year_segment.strip_suffix('-') {
        Some(year_part) => (year_part, true),
        None => (year_segment, false),
    };
    let year = i32::try_from(admissible_year(year_part, YearRule::Strict)?).ok()?;
    // The tail's one shape split: the dashed tail carries its own `-`
    // separator between the fields, the compact tail is a digit run
    // whose width is the shape — one or two digits a week alone,
    // three a week and its day.
    let (week_part, day_part) = if dashed {
        match tail.split_once('-') {
            Some((week_part, day_part)) => (week_part, Some(day_part)),
            None => (tail, None),
        }
    } else {
        match tail.len() {
            1 | 2 => (tail, None),
            3 => (tail.get(..2)?, Some(tail.get(2..)?)),
            _ => return None,
        }
    };
    // The fields' one gate, the read both arms share: a week of one
    // or two digits and a day of exactly one, digit runs only —
    // `str`'s own integer parse would admit a leading sign
    // (`2026W+1` as week 1), and the shape match alone bounds
    // nothing (a third dashed field rides the day's width check).
    let week = (1..=2).contains(&week_part.len()) && week_part.bytes().all(|b| b.is_ascii_digit());
    let day = day_part
        .map(|d| d.len() == 1 && d.as_bytes()[0].is_ascii_digit())
        .unwrap_or(true);
    if !(week && day) {
        return None;
    }
    let week: u32 = week_part.parse().ok()?;
    // The day-of-week's one literal read: a single digit 1-7 mapped
    // through `weekday_from_i`, whose total (the constructor fields'
    // own deliberately total map) is not this grammar's gate — the
    // literal bounds the day here and declines `0` and `8` (the
    // reference engine's own rejections, live-verified 2026.10.1),
    // Monday only when the day is absent.
    let dow = match day_part {
        Some(day_part) => {
            let day = day_part.parse::<i64>().ok()?;
            (1..=7).contains(&day).then(|| weekday_from_i(day))?
        }
        None => Weekday::Mon,
    };
    date_from_week(year, week, dow).ok()
}

fn parse_ordinal_date(s: &str) -> Option<NaiveDate> {
    if let Some((y, d)) = s.split_once('-') {
        if y.len() == 4 && d.len() == 3 && d.chars().all(|c| c.is_ascii_digit()) {
            return NaiveDate::from_yo_opt(y.parse().ok()?, d.parse().ok()?);
        }
    }
    if s.len() == 7 && s.chars().all(|c| c.is_ascii_digit()) {
        return NaiveDate::from_yo_opt(s[..4].parse().ok()?, s[4..].parse().ok()?);
    }
    None
}

/// A civil wall clock — the far-year fields `civil_wall` reads and
/// `civil_zoned_dt` completes (ADR-0683): one named shape, so the wall
/// clock is decoded once at construction and never re-packed by position
/// at a use site.
pub(super) struct CivilWall {
    pub(super) year: i64,
    pub(super) month: u32,
    pub(super) day: u32,
    pub(super) time: NaiveTime,
}

/// The wall clock a datetime body names — the one chrono-then-civil
/// ladder (ADR-0683) the localdatetime and zoned-literal paths share:
/// chrono first, the civil body claiming only a year outside chrono's
/// range, both declining meaning the unparseable body, which
/// [`parse_wall`] words on the consumer's kind.
pub(super) enum Wall {
    Chrono(NaiveDateTime),
    Civil(CivilWall),
}

/// The chrono-then-civil ladder (ADR-0683) on the consumer's own kind:
/// the one clock decode first ([`wall_body_clock`] on the one split's
/// time part — empty on a date-only body or a bare trailing separator,
/// naming midnight, a declining one the kind's own unparseable-text
/// rejection), then the date representation
/// the split's date part names — the flexible date ladder
/// ([`parse_date_flexible`], which owns the date part grammar beside
/// [`DATE_FORMS`], a year outside 0000..=9999 keeping its `+` through
/// its two-spelling trial) first, the civil fallback ([`civil_wall`])
/// claiming only a year outside chrono's range, and both declining the
/// same unparseable rejection. Only a date-time separator
/// ([`DATE_TIME_SEPARATORS`], either case — ISO 8601, as the reference
/// engine reads it) separates the date from the time: a space-separated
/// text is a rejection, never a silent rewrite, and neither part may
/// touch whitespace at the split's edges — the designator's sides and
/// the offset/bracket cut's alike ([`split_date_time`]'s decline, the
/// part trim that rule replaced). The decoded clock then
/// answers the one classify→error step both decode seams share
/// ([`checked_clock`] — the leap second first, then the
/// seconds-fraction budget), on the same kind before the wall is
/// handed on: no consumer can build the value a rejected text names,
/// the precedence between the two rejections lives in the classifier
/// alone, and every rejection — the decline and the classified alike —
/// rides the seam's one error channel.
pub(super) fn parse_wall(
    kind: TemporalKind,
    split: DateTimeSplit<'_>,
    year_rule: YearRule,
) -> Result<Wall> {
    // The one split of the body, each outcome named, handed in by the
    // seam that made it (the zoned seam's guard reads the same value),
    // and the time text a plain part: empty on a date-only body (the
    // same midnight wall a bare trailing separator names) — never an
    // `Option` the arms below re-open or a sentinel the classifier is
    // handed. A declined split — whitespace at a part's edge, against
    // the designator or the zone cut — is the kind's own
    // unparseable-text rejection, worded here once.
    let (date_s, time_s) = match split {
        DateTimeSplit::DateTime { date, time } => (date, time),
        DateTimeSplit::DateOnly(date) => (date, ""),
        DateTimeSplit::Declined => return Err(unparseable_temporal_text(kind)),
    };
    // The one clock decode, ahead of the ladder: the ladder below picks
    // only the date representation.
    let time = wall_body_clock(time_s).ok_or_else(|| unparseable_temporal_text(kind))?;
    let wall = match parse_date_flexible(date_s) {
        Some(date) => Wall::Chrono(date.and_time(time)),
        None => Wall::Civil(
            civil_wall(date_s, time, year_rule).ok_or_else(|| unparseable_temporal_text(kind))?,
        ),
    };
    // The check only — the clock it returns is the one decoded above,
    // and the text it reads is the split's own time part, the empty
    // text of a date-only body included (its constructed midnight
    // carries no fraction to budget and no second to name).
    checked_clock(kind, time, time_s)?;
    Ok(wall)
}

fn parse_localdatetime_str(s: &str, year_rule: YearRule) -> Result<Temporal> {
    let (body, off) = split_offset(s);
    // A local datetime carries no offset and no zone: when the shared
    // split finds an offset marker, the whole literal is refused — the
    // reference engine rejects the text, it never reads the wall clock
    // out of it and silently drops the zone. A bracketed zone without an
    // offset marker reaches the body parse below and fails there under
    // the same rejection.
    if off.is_some() {
        return Err(unparseable_temporal_text(TemporalKind::LocalDateTime));
    }
    // The seam words every rejection on the local kind: the unparseable
    // decline its own text, the classified rejections their messages —
    // the leap second the reference engine's component text, the
    // over-wide seconds fraction the fraction family's per-type text.
    match parse_wall(
        TemporalKind::LocalDateTime,
        split_date_time(body),
        year_rule,
    )? {
        Wall::Chrono(dt) => Ok(Temporal::LocalDateTime(dt)),
        Wall::Civil(CivilWall {
            year,
            month,
            day,
            time,
        }) => Ok(Temporal::CivilDateTime {
            year,
            month,
            day,
            time,
        }),
    }
}

/// The time-of-day ladder's decode, before any policy: the one spelling
/// every time-text reader shares — the time kinds' funnel
/// ([`time_component`]) and the wall clock's decode
/// ([`wall_body_clock`], read once at the wall seam), which hand the
/// decoded clock to the funnels and the wall seam, where the one
/// classify→error step ([`checked_clock`]) answers for every reader.
/// `None` — no ladder row matched — is the unparseable text, which
/// every reader's kind owner words with its own rejection
/// ([`unparseable_temporal_text`]).
fn decode_time_of_day(input: &str) -> Option<NaiveTime> {
    compact_time_text(input)
        .as_deref()
        .and_then(parse_time_formats)
}

/// The text the time-of-day ladder parses: the literal with its decimal
/// separator normalized, and a bare digit run completed into its
/// six-digit compact spelling (hour alone, hour and minute). Every other
/// shape — the six-digit form, the colon spellings, junk — parses as
/// written. A digit run of any other length is not a compact form, and a
/// digit run under a fraction is a form only at six digits (`12345.5` is
/// not `12:34:05.5` — the ladder's numeric rows read one-or-two digits):
/// `None`, the unparseable text the kind owner words.
fn compact_time_text(input: &str) -> Option<std::borrow::Cow<'_, str>> {
    let s = decimal_comma_as_dot(input);
    if !s.chars().all(|c| c.is_ascii_digit()) {
        // A fraction form is the ladder's own six-digit run; a shorter
        // one is a near-miss, not a form.
        if let Some((run, frac)) = s.split_once('.') {
            if run.chars().all(|c| c.is_ascii_digit())
                && frac.chars().all(|c| c.is_ascii_digit())
                && run.len() != 6
            {
                return None;
            }
        }
        return Some(s);
    }
    match s.len() {
        1 | 2 => Some(std::borrow::Cow::Owned(format!("{s:0>2}0000"))),
        4 => Some(std::borrow::Cow::Owned(format!("{s}00"))),
        6 => Some(s),
        _ => None,
    }
}

/// The one time-of-day spelling mechanism, shared by the literal and its
/// padded compact form: the format ladder. The `%.f` rows own the
/// optional fraction, so a tail that is not a pure digit run — an offset
/// marker, junk — matches no row. `None` — no row matched; the funnel
/// owns the rejection.
fn parse_time_formats(s: &str) -> Option<NaiveTime> {
    ["%H:%M:%S%.f", "%H:%M", "%H%M%S%.f"]
        .iter()
        .find_map(|fmt| NaiveTime::parse_from_str(s, fmt).ok())
}

pub fn datetime_from_epoch(seconds: i64, nanos: i64) -> Result<Temporal> {
    let utc = chrono::DateTime::from_timestamp(seconds, nanos.clamp(0, 999_999_999) as u32)
        .ok_or_else(|| Error::ty("epoch out of range"))?
        .naive_utc();
    Ok(Temporal::DateTime {
        utc,
        offset: 0,
        zone: Some("Z".into()),
    })
}

pub fn datetime_from_epoch_millis(ms: i64) -> Result<Temporal> {
    datetime_from_epoch(ms.div_euclid(1000), (ms.rem_euclid(1000)) * 1_000_000)
}

/// The date-time separator's accepted spellings: ISO 8601's `T` and the
/// lowercase twin the reference engine accepts beside it
/// (`localdatetime('2024-02-29t10:15')` answers `2024-02-29T10:15`
/// there, either case in either position) — one table for every reader
/// of the separator fact: the one body split ([`split_date_time`]) and
/// the offset split's `-`-arm shape test ([`split_offset`]). Not the
/// time kinds' leading designator vocabulary
/// ([`TemporalKind::designator_spellings`]): that prefix position is
/// its own rule, and the reference engine accepts a lowercase `t` there
/// for `time` only. No date spelling carries either letter, so the
/// splits and the shape test need no other guard.
pub(super) const DATE_TIME_SEPARATORS: [char; 2] = ['T', 't'];

/// The one date-time split of a datetime body, each outcome named: the
/// date part and the time text around the first separator spelling
/// ([`DATE_TIME_SEPARATORS`]); the date part alone when the body
/// carries no separator (a date-only body); or [`DateTimeSplit::Declined`]
/// — the unparseable text the wall seam ([`parse_wall`]) words on its
/// kind — when whitespace sits at a part's edge, wherever the body's
/// cuts left it: against the designator (a part's end beside the
/// separator, the time part's start after it) or against the
/// offset/bracket cut that produced the body ([`split_offset`], the
/// bracket split in `zoned.rs`). Every edge the part trim this rule
/// replaces silently removed, where the reference engine answers its
/// cannot-parse family, either separator case included. Interior
/// whitespace is not this rule's: away from the edges each part keeps
/// its own field grammar (`2024- 02-29`, `12: 00`). Every reader of the
/// parts reads this one split: the zoned seam's date-only guard
/// ([`DateTimeSplit::names_time_part`]) and the wall seam — its one
/// clock decode ([`wall_body_clock`]) and its date ladder — and the
/// rejection classifier, which the seam hands the same time part; no
/// second split of the body exists.
pub(super) enum DateTimeSplit<'a> {
    DateTime { date: &'a str, time: &'a str },
    DateOnly(&'a str),
    Declined,
}

impl DateTimeSplit<'_> {
    /// Whether the split's body names a time part — the classification
    /// [`wall_body_clock`] states: a part is named only when the split
    /// found a separator and the part it split off is non-empty
    /// (`2024-02-29` and `2024-02-29T` both name no time part — the wall
    /// seam reads the latter as midnight, the same class as the former),
    /// and a declined body — whitespace at a part's edge — names none
    /// either: the guard's rejection is the same unparseable text the
    /// wall decode answers a declined body with. The zoned literal's
    /// date-only guard (`zoned::parse_zoned_dt`) reads this same fact
    /// off the one split it hands the wall seam, so the whole-literal
    /// rejection and the midnight completion answer one classification
    /// — no site re-derives it, and the body is split once.
    pub(super) fn names_time_part(&self) -> bool {
        matches!(self, DateTimeSplit::DateTime { time, .. } if !time.is_empty())
    }
}

pub(super) fn split_date_time(body: &str) -> DateTimeSplit<'_> {
    // The edge rule over every part, on the one edge-whitespace
    // predicate ([`edge_whitespace`]) the whole-string rule shares:
    // whitespace at either edge of either part is the decline — the
    // designator's sides and the offset/bracket cut's alike, wherever
    // the body's cuts left the edge — the reference engine's rejection,
    // never the part trim that silently removed it. No part begins
    // with whitespace today (each starts at the literal's own start,
    // which the whole-string rule keeps clean, and the cuts take
    // suffixes), but the rule reads the edge wherever it sits — it
    // leans on no distant invariant to hold.
    match body.split_once(DATE_TIME_SEPARATORS) {
        Some((date, time)) if edge_whitespace(date) || edge_whitespace(time) => {
            DateTimeSplit::Declined
        }
        Some((date, time)) => DateTimeSplit::DateTime { date, time },
        None if edge_whitespace(body) => DateTimeSplit::Declined,
        None => DateTimeSplit::DateOnly(body),
    }
}

/// The wall clock a datetime body's split names — the one time decode,
/// read once at the wall seam ([`parse_wall`]) ahead of the date
/// ladder, from the one split's ([`split_date_time`]) time part: an
/// empty part is midnight (a date-only body's absent part and a bare
/// trailing separator's empty part name the same wall), and any other
/// is decoded through the time-of-day ladder, its own grammar (`None`
/// is the unparseable time part, a decline never a midnight
/// substitution).
fn wall_body_clock(time: &str) -> Option<NaiveTime> {
    if time.is_empty() {
        return Some(NaiveTime::MIN);
    }
    decode_time_of_day(time)
}

/// Split a trailing offset off a temporal literal's body. The zone
/// designator — [`ZONE_DESIGNATOR_SPELLINGS`], the one spelling table
/// the offset grammar and the zone classifier read — and `+` split
/// wherever they are found: neither spelling appears in a date
/// spelling, so its position needs no body-shape test, and the found
/// spelling onward is the offset string handed to the one grammar
/// ([`zone::parse_offset`]), so a tail after the designator (`…Zjunk`)
/// is that grammar's rejection, never a silently dropped suffix. A `-`
/// does — the month's own dash is a `-` a date body legitimately
/// carries — so the `-` arm splits only after a body carrying a
/// date-time separator ([`DATE_TIME_SEPARATORS`]) or `:`, the one shape
/// a legal offset takes in a date-bearing kind (`2024-02` is
/// year-month, not the year `2024` with a `-02` offset). The `time`
/// kind's compact-dash rule — a body with neither separator nor `:` can
/// still be a compact time-of-day whose tail is its offset — is
/// [`split_time_offset`]'s own, on top of this split.
pub(super) fn split_offset(s: &str) -> (&str, Option<&str>) {
    if let Some(i) = s.find(ZONE_DESIGNATOR_SPELLINGS) {
        return (&s[..i], Some(&s[i..]));
    }
    if let Some(i) = s.rfind('+') {
        if i > 0 {
            return (&s[..i], Some(&s[i..]));
        }
    }
    if let Some(i) = s.rfind('-') {
        if i > 0
            && s.as_bytes()[i - 1].is_ascii_digit()
            && (s[..i].contains(DATE_TIME_SEPARATORS) || s[..i].contains(':'))
        {
            return (&s[..i], Some(&s[i..]));
        }
    }
    (s, None)
}

/// A `time` literal's offset split: [`split_offset`]'s grammar plus the
/// compact-dash rule only that kind earns — a `time` body with no
/// date-time separator and no `:` is a compact time-of-day, so a
/// digits-and-separator run before a trailing `-` is the time and the
/// tail its offset ([`compact_time_offset`], the time kind's one
/// spelling of it — its digit-and-dot body test is itself the
/// no-separator/no-`:` test, so the rule is stated once there).
fn split_time_offset(s: &str) -> (&str, Option<&str>) {
    if let Some(i) = s.rfind('-') {
        if i > 0
            && s.as_bytes()[i - 1].is_ascii_digit()
            && compact_time_offset(&s[..i], &s[i + 1..])
        {
            return (&s[..i], Some(&s[i..]));
        }
    }
    split_offset(s)
}

/// The far-year civil half of the wall ladder (ADR-0683): the civil
/// fields a date part whose year is outside chrono's range names, from
/// the clock the seam already decoded — or `None`, when the date part
/// declines and the unparseable body's rejection stands at the seam.
/// The date part is claimed only through the one date decoder's civil
/// arm ([`decode_strict_date`]): an in-range year is not the
/// fallback's to take (an in-range body reached the civil fallback only
/// because the flexible ladder declined it, and the decline stands),
/// and an impossible calendar declines the same way — every other
/// decoder outcome is a `None` here. The body parts are the one
/// split's ([`split_date_time`]'s); the clock arrives already decoded,
/// and the rejection classification is not this half's: it happens
/// once at the wall seam's one classify→error step ([`checked_clock`]),
/// where both halves meet.
fn civil_wall(date_s: &str, time: NaiveTime, year_rule: YearRule) -> Option<CivilWall> {
    // The date part is claimed only through the decoder's civil arm.
    let Some(DecodedDate::Civil { year, month, day }) =
        decode_strict_date(date_s, year_rule).ok().flatten()
    else {
        return None;
    };
    Some(CivilWall {
        year,
        month,
        day,
        time,
    })
}
