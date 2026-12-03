//! Parsing of temporal values: ISO-8601 forms, CIP-228 patterns, and durations.

use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Weekday};

use crate::{Error, Result, Value};

use super::arith::days_in_month;
use super::clock::ClockKind;
use super::construct::date_from_week;
use super::constructor_name::constructor_kind;
use super::duration::parse_duration_iso;
use super::duration_pattern::parse_duration_pattern;
use super::field::first_month_of_quarter;
use super::pattern::{invalid_value, parse_instant_pattern};
use super::zone::{
    parse_offset, resolve_wall_forward, sub_offset, zone_kind, zone_offset_mismatch, OverlapPolicy,
    WrittenZone,
};
use super::{
    decimal_comma_as_dot, range_err, weekday_from_i, CivilZonedFields, Temporal, TemporalKind,
};

/// The one spelling of the reference engine's temporal-text rejection,
/// per kind: every text a kind's ISO grammar cannot read answers it,
/// attached once at the arm that owns the kind — the whole-string
/// whitespace rule at [`parse_iso`]'s entry, the date ladder, the time
/// kinds' funnel, the wall-clock body parse — as the duration family's
/// own
/// [`unparseable_duration_text`](super::duration::unparseable_duration_text)
/// already answers the duration rows. The duration family's helper keeps
/// that family's `ArgumentError` class; the clock kinds' rejection is
/// the core `TypeError`-class [`Error::ty`] they have always answered
/// with — a literal's compile-time construction re-classes it to the
/// reference engine's `SyntaxError`, while a per-row value keeps the
/// runtime class (the compile-time/runtime split the engine already
/// pins).
fn unparseable_temporal_text(kind: TemporalKind) -> Error {
    match kind {
        TemporalKind::Duration => super::duration::unparseable_duration_text(),
        clock => Error::ty(format!("Text cannot be parsed to a {}", clock.camel_name())),
    }
}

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
    // The one literal-entry whitespace rule, in the classified kind's
    // own spelling: the ISO temporal grammar admits no surrounding
    // whitespace, where the entry trim this replaces silently removed
    // it — the reference engine rejects `date(' 2024-02-29')` as
    // unparseable text of the kind, on either side and on both. Interior
    // whitespace is not this rule's: each parser keeps its own part
    // grammar (chrono's between-field leniency, the split date part's
    // trim in [`parse_date_flexible`]).
    if s != s.trim() {
        return Err(unparseable_temporal_text(known));
    }
    match known {
        TemporalKind::Date => parse_date_str(s),
        TemporalKind::LocalTime => parse_local_time(s),
        TemporalKind::Time => parse_zoned_time(s),
        TemporalKind::LocalDateTime => parse_localdatetime_str(s),
        TemporalKind::DateTime => parse_zoned_dt(s),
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
/// unparseable-text rejection, and the leap-second rejection — the one
/// owner both time-kind parses call, so neither policy can drift
/// between them. The datetime kinds never pass through here: their
/// bodies hand the decoded clock to the wall seam
/// ([`wall_of_chrono`], [`wall_of_civil`]), where the same leap-second
/// classification answers for them.
fn time_component(kind: TemporalKind, text: &str) -> Result<NaiveTime> {
    let time = decode_time_of_day(text).ok_or_else(|| unparseable_temporal_text(kind))?;
    if is_second_sixty(time) {
        return Err(second_of_minute());
    }
    Ok(time)
}

/// A `time` literal: the bracketed-zone rejection and the offset split
/// are the kind's whole grammar — a literal carrying no offset marker
/// reads as the offset-zero wall clock. A `time` literal has no date, so
/// a bracketed zone name is not assignable to it; the reference engine
/// rejects the literal rather than dropping the zone.
fn parse_zoned_time(s: &str) -> Result<Temporal> {
    if s.contains('[') {
        return Err(Error::argument_error(
            "Using a named time zone is not valid for a time without a date.",
        ));
    }
    let (body, off) = split_time_offset(s);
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
        s,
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

/// Whether `year` is inside chrono's `NaiveDate` range — the one statement
/// of the chrono/civil representation split, consulted by the date parse,
/// the far-year body parse, and the named-zone rejection's bounds.
fn in_chrono_year_range(year: i64) -> bool {
    (i64::from(NaiveDate::MIN.year())..=i64::from(NaiveDate::MAX.year())).contains(&year)
}

fn parse_civil_ymd(s: &str) -> Option<(i64, u32, u32)> {
    // The fields read right-to-left, the year last: the `i64` year parse
    // owns the sign grammar (at most one leading sign, digits after —
    // `++2024-01-01` and `-+2024-01-01` are not years), and the
    // three-part split owns the field count (a fourth dash field joins
    // the year part, which then cannot parse — `2024-01-01-05` has no
    // slot), the same three-field rule [`parse_duration_date`] carries.
    // The part trim is [`wall_body_clock`]'s, at the split a
    // `T`-separated body hands this ladder; the whole-literal entry has
    // no surrounding whitespace to trim ([`parse_iso`]'s rule rejected
    // it).
    let mut parts = s.rsplitn(3, '-');
    let day = parts.next()?.parse().ok()?;
    let month = parts.next()?.parse().ok()?;
    let year = parts.next()?.parse::<i64>().ok()?;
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

fn parse_date_str(s: &str) -> Result<Temporal> {
    if let Some((year, month, day)) = parse_civil_ymd(s) {
        // One calendar check per branch: inside chrono's range
        // `NaiveDate::from_ymd_opt` is the calendar, and outside it
        // `is_civil_date` is (the check chrono cannot make for an i64 year).
        // The split only chooses the representation.
        if in_chrono_year_range(year) {
            let date =
                NaiveDate::from_ymd_opt(i32::try_from(year).map_err(|_| range_err())?, month, day)
                    .ok_or_else(|| Error::ty(format!("invalid date '{s}'")))?;
            return Ok(Temporal::Date(date));
        }
        if !is_civil_date(year, month, day) {
            return Err(Error::ty(format!("invalid date '{s}'")));
        }
        return Ok(Temporal::CivilDate { year, month, day });
    }
    // The flexible ladder tries the written spelling and its `+`-stripped
    // twin itself, so this arm hands it the literal as classified.
    parse_date_flexible(s)
        .map(Temporal::Date)
        .ok_or_else(|| unparseable_temporal_text(TemporalKind::Date))
}

/// Whether `(year, month, day)` names a proleptic-Gregorian calendar date
/// for any `i64` year — the check chrono cannot make outside its own range.
fn is_civil_date(year: i64, month: u32, day: u32) -> bool {
    days_in_month(year, month).is_some_and(|length| (1..=length).contains(&day))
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

/// The date-part spellings `parse_date_flexible` accepts, in try order:
/// the quarter form, the dashed and compact ISO calendars, the year-month,
/// compact year-month and year-alone completions, then the week and
/// ordinal forms. One entry per spelling — adding one is a row, not a
/// branch in the chain.
const DATE_FORMS: &[fn(&str) -> Option<NaiveDate>] = &[
    quarter_date,
    |t| NaiveDate::parse_from_str(t, "%Y-%m-%d").ok(),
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
    // without a width cap but caps an unsigned one at four digits, so a
    // year outside 0000..=9999 needs its `+` — the written spelling
    // first, then the `+`-stripped twin the compact and quarter rows
    // expect. The twin is the written spelling's own single `+`, taken
    // only while a digit follows it, so a second sign character
    // (`++2024-01-01`, `+-2024-01-01`) never reaches a ladder row that
    // would read the remainder's sign. The part trim is
    // [`wall_body_clock`]'s, at the split a `T`-separated body hands
    // this ladder; the whole-literal entry has no surrounding
    // whitespace to trim ([`parse_iso`]'s rule rejected it).
    let stripped = s
        .strip_prefix('+')
        .filter(|rest| rest.as_bytes().first().is_some_and(u8::is_ascii_digit));
    [Some(s), stripped]
        .into_iter()
        .flatten()
        .find_map(|t| DATE_FORMS.iter().find_map(|form| form(t)))
}

fn parse_week_date(s: &str) -> Option<NaiveDate> {
    let compact = s.contains('W') && !s.contains('-');
    let rest = s.split_once('W')?.1;
    let year: i32 = s.split(['W', '-']).next()?.parse().ok()?;
    if compact {
        if rest.len() >= 3 {
            let week: u32 = rest.get(..2)?.parse().ok()?;
            let dow = rest.get(2..)?.parse::<u32>().unwrap_or(1);
            return date_from_week(year, week, weekday_from_i(i64::from(dow))).ok();
        }
        let week: u32 = rest.parse().ok()?;
        return date_from_week(year, week, Weekday::Mon).ok();
    }
    let parts: Vec<&str> = rest.split('-').collect();
    let week: u32 = parts.first()?.parse().ok()?;
    let dow = parts
        .get(1)
        .and_then(|p| p.parse::<i64>().ok())
        .unwrap_or(1);
    date_from_week(year, week, weekday_from_i(dow)).ok()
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
struct CivilWall {
    year: i64,
    month: u32,
    day: u32,
    time: NaiveTime,
}

/// The wall clock a datetime body names — the one chrono-then-civil
/// ladder (ADR-0683) the localdatetime and zoned-literal paths share:
/// chrono first, the civil body claiming only a year outside chrono's
/// range, both declining meaning the unparseable body ([`parse_wall`]'s
/// `None`, worded at the kind owner).
enum Wall {
    Chrono(NaiveDateTime),
    Civil(CivilWall),
    /// The decode of a body naming second-of-minute 60 — the leap second
    /// the reference engine rejects everywhere. Its own arm, so every
    /// `Wall` consumer answers the rejection ([`second_of_minute`]) and
    /// none can silently build the invalid `:60` time.
    LeapSecond,
}

/// The chrono-then-civil ladder (ADR-0683) as one [`Option`] chain:
/// chrono first, the civil fallback claiming only a year outside
/// chrono's range, and both declining is the unparseable body — which
/// the kind owner words with its own rejection
/// ([`unparseable_temporal_text`]). Each decode hands its clock to the
/// seam's own leap-second classification.
fn parse_wall(body: &str) -> Option<Wall> {
    parse_naive_dt(body)
        .map(wall_of_chrono)
        .or_else(|| civil_wall(body).map(wall_of_civil))
}

/// The chrono ladder's decode as a [`Wall`]: a wall clock naming
/// second-of-minute 60 ([`is_second_sixty`]) is the [`Wall::LeapSecond`]
/// rejection, so the check rides the shared decode and no consumer can
/// skip it.
fn wall_of_chrono(dt: NaiveDateTime) -> Wall {
    if is_second_sixty(dt.time()) {
        Wall::LeapSecond
    } else {
        Wall::Chrono(dt)
    }
}

/// [`wall_of_chrono`]'s civil sibling: the same classification for the
/// far-year civil decode, so both wall-clock decodes answer the one
/// leap-second channel.
fn wall_of_civil(wall: CivilWall) -> Wall {
    if is_second_sixty(wall.time) {
        Wall::LeapSecond
    } else {
        Wall::Civil(wall)
    }
}

fn parse_localdatetime_str(s: &str) -> Result<Temporal> {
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
    // The body parse's decline is the local kind's own rejection — the
    // same spelling the offset marker above answers — except the leap
    // second, which carries the reference engine's component message.
    match parse_wall(body).ok_or_else(|| unparseable_temporal_text(TemporalKind::LocalDateTime))? {
        Wall::Chrono(dt) => Ok(Temporal::LocalDateTime(dt)),
        Wall::LeapSecond => Err(second_of_minute()),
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
/// every time-text reader shares — the time kinds' parses
/// ([`parse_local_time`], [`parse_zoned_time`], which reject a decoded
/// second 60) and the wall-clock decodes ([`parse_naive_dt`]'s fallback
/// arm and [`civil_wall`]), which hand the decoded clock to the wall
/// seam, where one classification per decode ([`wall_of_chrono`],
/// [`wall_of_civil`]) answers it. `None` — no ladder row matched — is
/// the unparseable text, which every reader's kind owner words with its
/// own rejection ([`unparseable_temporal_text`]).
fn decode_time_of_day(input: &str) -> Option<NaiveTime> {
    compact_time_text(input)
        .as_deref()
        .and_then(parse_time_formats)
}

/// Whether a decoded clock names a text second 60: chrono's decode models
/// the leap second as second 59 with a nanosecond count at or past one
/// second, for any minute — the marker is the nanosecond count alone.
fn is_second_sixty(time: NaiveTime) -> bool {
    time.nanosecond() >= 1_000_000_000
}

/// The one second-of-minute rejection, the reference engine's own
/// message: its second-of-minute range is 0 - 59, and the text names 60 —
/// the only out-of-range second the decode admits (61 is not a modeled
/// leap second and fails the ladder as unparseable text).
fn second_of_minute() -> Error {
    Error::ty("Invalid value for SecondOfMinute (valid values 0 - 59): 60")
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

/// The `T`-split of a datetime body and its clock — the one tail both
/// body ladders ([`parse_naive_dt`], [`civil_wall`]) share: the part
/// before the first `T` is the date part, trimmed here — the one part
/// trim, at the one split point both ladders read the part from (a
/// split-off date part may carry the interior whitespace of the literal
/// before the designator, `…W09 T12:00`, which the literal-entry rule
/// never sees; the whole literal's own surrounding whitespace is
/// [`parse_iso`]'s rejection) — an absent or empty time part is
/// midnight, and a present one is decoded through the time-of-day
/// ladder, its own grammar (`None` is the unparseable time part, a
/// decline never a midnight substitution).
fn wall_body_clock(body: &str) -> Option<(&str, NaiveTime)> {
    let (date_s, time_s) = body.split_once('T').unwrap_or((body, ""));
    let date_s = date_s.trim();
    let time = if time_s.is_empty() {
        NaiveTime::MIN
    } else {
        decode_time_of_day(time_s)?
    };
    Some((date_s, time))
}

/// The naive body parse of a datetime wall body — the body already
/// offset-split by its kind's owner ([`split_offset`], the one split
/// point, at [`parse_localdatetime_str`] and [`parse_zoned_dt`]); this
/// ladder reads the wall body only, never re-deriving the split. Only
/// `T` separates the date from the time (ISO 8601, as Neo4j reads it):
/// a space-separated text is a rejection, never a silent rewrite. The
/// one datetime grammar: the `T`-split body through the shared date and
/// time ladders, so [`DATE_FORMS`] and [`parse_time_formats`] own the
/// part grammars — a year outside 0000..=9999 keeps its `+` through
/// [`parse_date_flexible`]'s two-spelling trial. Every decline is the
/// unparseable body, which the kind owner words with its own rejection.
fn parse_naive_dt(body: &str) -> Option<NaiveDateTime> {
    let (date_s, time) = wall_body_clock(body)?;
    let date = parse_date_flexible(date_s)?;
    Some(date.and_time(time))
}

/// Split a trailing offset off a temporal literal's body. `Z` and `+`
/// split wherever they are found: neither glyph appears in a date
/// spelling, so its position needs no body-shape test. A `-` does — the
/// month's own dash is a `-` a date body legitimately carries — so the
/// `-` arm splits only after a body carrying `T` or `:`, the one shape a
/// legal offset takes in a date-bearing kind (`2024-02` is year-month,
/// not the year `2024` with a `-02` offset). The `time` kind's
/// compact-dash rule — a body with neither `T` nor `:` can still be a
/// compact time-of-day whose tail is its offset — is
/// [`split_time_offset`]'s own, on top of this split.
fn split_offset(s: &str) -> (&str, Option<&str>) {
    if let Some(i) = s.find('Z') {
        return (&s[..i], Some("Z"));
    }
    if let Some(i) = s.rfind('+') {
        if i > 0 {
            return (&s[..i], Some(&s[i..]));
        }
    }
    if let Some(i) = s.rfind('-') {
        if i > 0
            && s.as_bytes()[i - 1].is_ascii_digit()
            && (s[..i].contains('T') || s[..i].contains(':'))
        {
            return (&s[..i], Some(&s[i..]));
        }
    }
    (s, None)
}

/// A `time` literal's offset split: [`split_offset`]'s grammar plus the
/// compact-dash rule only that kind earns — a `time` body with no `T` or
/// `:` is a compact time-of-day, so a digits-and-separator run before a
/// trailing `-` is the time and the tail its offset
/// ([`compact_time_offset`], the time kind's one spelling of it — its
/// digit-and-dot body test is itself the no-`T`/no-`:` test, so the rule
/// is stated once there).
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

/// The one spelling of a named zone contradicted by a supplied offset.
/// A supplied offset must name the zone's own offset at that wall clock; a
/// contradicting offset is rejected, never silently replaced by the zone's.
/// The one check every non-overlap zone arm shares.
fn check_matching_offset(zone: &str, want: Option<i32>, actual: i32) -> Result<()> {
    if want.is_some_and(|want| want != actual) {
        return Err(zone_offset_mismatch(zone));
    }
    Ok(())
}

fn parse_zoned_dt(s: &str) -> Result<Temporal> {
    // The bracket, when present, ends the body: the core is split once,
    // and the bracket decides what the offset that split finds is —
    // beside a bracket it disambiguates the wall clock inside a DST
    // overlap (`datetime('2020-10-25T02:30+01:00[Europe/Stockholm]')` is
    // the post-transition 02:30, not an error), without one it is itself
    // the zone spec.
    let (core, bracket) = s
        .split_once('[')
        .map_or((s, None), |(c, z)| (c, Some(z.trim_end_matches(']'))));
    let (body, off) = split_offset(core);
    let (zone_part, body_offset) = match bracket {
        Some(zone) => (Some(zone), off),
        None => (off, None),
    };
    // The wall-clock ladder the localdatetime path shares (ADR-0683):
    // chrono first, the civil fallback claiming only a far year — both
    // declining is the unparseable body, worded here in the datetime
    // kind's own spelling — and the civil completion runs only under an
    // offset or `Z` zone spec.
    let local =
        match parse_wall(body).ok_or_else(|| unparseable_temporal_text(TemporalKind::DateTime))? {
            Wall::Chrono(dt) => dt,
            Wall::LeapSecond => return Err(second_of_minute()),
            Wall::Civil(wall) => return civil_zoned_dt(s, zone_part, body_offset, wall),
        };
    if let Some(z) = zone_part {
        let want = body_offset.map(parse_offset).transpose()?;
        // Every arm answers the same three facts — the (possibly
        // gap-shifted) wall clock, its offset, and the zone spelling to
        // keep — and the value is built once.
        let spec = zone_kind(z);
        let (local, offset, zone) = match spec.written() {
            // A supplied offset must name the zone's own occurrence of
            // the wall clock (never silently replaced); without one an
            // overlap resolves at its earliest (pre-transition)
            // occurrence, and a gap shifts forward only when none was
            // written.
            None => {
                let policy = want.map_or(OverlapPolicy::Earliest, OverlapPolicy::Require);
                let (local, offset) = resolve_wall_forward(z, local, policy)?;
                (local, offset, Some(z.to_string()))
            }
            Some(written) => {
                let (offset, zone) = resolve_written_zone(written, z, want)?;
                (local, offset, zone)
            }
        };
        return Ok(Temporal::DateTime {
            utc: sub_offset(local, offset)?,
            offset,
            zone,
        });
    }
    Ok(Temporal::DateTime {
        utc: local,
        offset: 0,
        zone: Some("Z".into()),
    })
}

/// The far-year civil body of a zoned literal (ADR-0683): the wall clock
/// a `Y-M-D` body whose year is outside chrono's range names — the one
/// body parse the localdatetime and zoned-literal paths share — or
/// `None`, when the unparseable body's rejection stands at the kind
/// owner. `None` unless the year is outside chrono's range (an in-range
/// body reached a civil fallback only because the chrono parse declined
/// it, and the decline stands). The body tail is [`wall_body_clock`]'s;
/// the second-of-minute classification is not this decode's: it happens
/// once at the wall seam ([`wall_of_civil`]), where both decodes meet.
fn civil_wall(body: &str) -> Option<CivilWall> {
    // The shared body tail: the `T`-split and the midnight-or-decode
    // clock, with the date part left to this ladder's own civil parse.
    let (date_s, time) = wall_body_clock(body)?;
    let (year, month, day) = parse_civil_ymd(date_s)?;
    if in_chrono_year_range(year) {
        return None;
    }
    // The calendar check `parse_date_str` applies to its civil branch: an
    // impossible far-year date declines, so the chrono parse's `invalid
    // date` rejection stands instead of a stored impossible value.
    if !is_civil_date(year, month, day) {
        return None;
    }
    // The decoded clock is handed to the seam unchecked: a second 60 is
    // classified there, never here.
    Some(CivilWall {
        year,
        month,
        day,
        time,
    })
}

/// Complete a far-year zoned datetime (ADR-0683): the civil wall clock
/// plus an offset or `Z` zone spec — the two spellings whose completion
/// never runs a zone-calendar resolution. A named zone at a far year keeps
/// the rejection; the resolver is chrono-bound there.
fn civil_zoned_dt(
    s: &str,
    zone_part: Option<&str>,
    body_offset: Option<&str>,
    wall: CivilWall,
) -> Result<Temporal> {
    let CivilWall {
        year,
        month,
        day,
        time,
    } = wall;
    let want = body_offset.map(parse_offset).transpose()?;
    let (offset, zone) = match zone_part {
        // No offset and no bracket: the UTC reading, as the chrono path.
        None => (0, Some("Z".to_string())),
        Some(z) => match zone_kind(z).written() {
            Some(written) => resolve_written_zone(written, z, want)?,
            None => {
                return Err(Error::ty(format!(
                    "cannot parse datetime '{s}': a named time zone needs a year within \
                     {}..={}",
                    NaiveDate::MIN.year(),
                    NaiveDate::MAX.year()
                )))
            }
        },
    };
    Ok(Temporal::CivilZoned(Box::new(CivilZonedFields {
        year,
        month,
        day,
        time,
        offset,
        zone,
    })))
}

/// The `(offset, zone spelling)` a written-offset zone spec completes to
/// — the one policy the chrono path and the far-year civil fallback
/// share: `Z` and a numeric offset stay offset-only, a `GMT`/`UTC`
/// prefixed one keeps its spelling as the value's zone, and a supplied
/// offset must match the zone's own (never silently replaced).
fn resolve_written_zone(
    written: WrittenZone,
    z: &str,
    want: Option<i32>,
) -> Result<(i32, Option<String>)> {
    match written {
        WrittenZone::Utc => {
            check_matching_offset(z, want, 0)?;
            Ok((0, Some("Z".to_string())))
        }
        WrittenZone::Fixed | WrittenZone::Prefixed => {
            let offset = parse_offset(z)?;
            check_matching_offset(z, want, offset)?;
            let zone = matches!(written, WrittenZone::Prefixed).then(|| z.to_string());
            Ok((offset, zone))
        }
    }
}
