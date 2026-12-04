//! The date-part grammar the flexible ladder reads: the one table of
//! spelling rows ([`DATE_FORMS`]) `parse_date_flexible` walks, each row
//! one date spelling — the quarter form, the dashed and compact ISO
//! calendars, the completion spellings, the week forms and the ordinal
//! forms. The grammar this module states is the date part's alone: the
//! part is the one split's ([`parse::split_date_time`]'s), its edges
//! already declined there, and the wall seam ([`parse::parse_wall`])
//! hands it to the ladder [`parse`] owns. The year admission
//! ([`parse::admissible_year`]) is the one policy the width-varying
//! rows (the dashed calendar and the week spellings) consult; the
//! fixed-width unsigned slots state their own digit-run guards, and
//! the two sign-carrying four-character slots (year-month, dashed
//! ordinal) read the reference engine's expanded year out of the slot
//! (live-verified 2026.10.2).

use chrono::NaiveDate;

use crate::Result;

use super::construct::date_from_week;
use super::field::first_month_of_quarter;
use super::field_rules::check_day_of_week_value;
use super::parse::{admissible_year, parse_dashed_calendar, FieldGrammar, YearRule};
use super::weekday_from_i;

/// The ISO quarter date form `YYYYQn` — the first day of that quarter,
/// as a built date (the fall-through family's contract, like the week
/// rows beside it). Live-verified contract (2026.10.1): a leading `+`
/// is optional ([`with_optional_plus`]'s twin strips it), the year is
/// exactly four unsigned digits, `Q` is uppercase and the quarter 1-4 —
/// lowercase `q`, short years and `-` signs are rejections, never
/// quarter spellings. The month is [`first_month_of_quarter`], the
/// field module's one derivation of the quarter→month relation.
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

/// The compact ISO calendar row of [`DATE_FORMS`]: chrono's `%Y%m%d`.
fn compact_calendar_date(t: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(t, "%Y%m%d").ok()
}

/// The year-month completion row of [`DATE_FORMS`] — `YYYY-MM`, the
/// month's first day. The year slot's four characters carry the
/// reference engine's expanded year — the sign reads out of the slot
/// (live-verified 2026.10.2: `date('-123-01')` answers -0123-01-01
/// and `date('+123-01')` 0123-01-01 there), `str`'s own integer parse
/// the read; the month slot is its digit run alone (`2024-+1` is
/// unparseable text there, where `u32`'s own parse would admit the
/// `+`), the two the fixed width already bounds. The wider expanded
/// widths (`+10000-01`, also live) do not fit the seven-character
/// form.
fn year_month_date(t: &str) -> Option<NaiveDate> {
    (t.len() == 7 && t.as_bytes().get(4) == Some(&b'-'))
        .then(|| {
            let month = t.get(5..)?;
            month
                .bytes()
                .all(|b| b.is_ascii_digit())
                .then(|| NaiveDate::from_ymd_opt(t[..4].parse().ok()?, month.parse().ok()?, 1))
                .flatten()
        })
        .flatten()
}

/// The compact year-month completion row of [`DATE_FORMS`] — `YYYYMM`,
/// the month's first day, read through the compact calendar row
/// ([`compact_calendar_date`]'s decode, the canonical form's own).
fn compact_year_month_date(t: &str) -> Option<NaiveDate> {
    (t.len() == 6 && t.chars().all(|c| c.is_ascii_digit()))
        .then(|| compact_calendar_date(&format!("{t}01")))
        .flatten()
}

/// The year-alone completion row of [`DATE_FORMS`] — `YYYY`, January
/// the first.
fn year_alone_date(t: &str) -> Option<NaiveDate> {
    (t.len() == 4 && t.chars().all(|c| c.is_ascii_digit()))
        .then(|| NaiveDate::from_ymd_opt(t.parse().ok()?, 1, 1))
        .flatten()
}

/// The written spelling and its `+`-stripped twin — the two spellings
/// a sign-free fixed-width row reads (the quarter, compact and
/// completion rows, and the ordinal forms, whose own grammars take no
/// year sign; a year outside 0000..=9999 needs its `+` there, where
/// chrono's `%Y` scans a signed year's digits without a width cap and
/// an unsigned one at four digits or fewer, and a year under four
/// digits is declined by the dashed row's own width rule
/// [`dashed_calendar_date`] before chrono can read it). The year-sign
/// rows — the dashed calendar, the dashed week and the compact
/// week-alone spellings — read the written spelling alone: they keep
/// the sign through [`admissible_year`], and the compact week-date row
/// beside them takes no sign at all (the reference engine's own
/// grammar), so none of them may read the twin its sign was stripped
/// from. The twin is the written spelling's own single `+`, taken only
/// while a digit follows it, so a second sign character
/// (`++2024-01-01`, `+-2024-01-01`) never reaches a row that would
/// read the remainder's sign.
fn with_optional_plus(t: &str, row: fn(&str) -> Option<NaiveDate>) -> Option<NaiveDate> {
    let stripped = t
        .strip_prefix('+')
        .filter(|rest| rest.as_bytes().first().is_some_and(u8::is_ascii_digit));
    row(t).or_else(|| stripped.and_then(row))
}

/// One date-part spelling: a decline is `Ok(None)`, a rejection `Err`
/// — only the week rows reject (a day of week outside 1..=7).
type DateRow = fn(&str) -> Result<Option<NaiveDate>>;

/// The date-part spellings the flexible ladder accepts, in try order:
/// the quarter form, the dashed and compact ISO calendars, the
/// year-month, compact year-month and year-alone completions, then the
/// week (dashed and both compact shapes) and ordinal (dashed and
/// compact) forms. One entry per spelling — adding one is a row, not a
/// branch in the chain; the sign-free fixed-width rows read through
/// [`with_optional_plus`], the year-sign rows read the written
/// spelling alone.
const DATE_FORMS: &[DateRow] = &[
    |t| Ok(with_optional_plus(t, quarter_date)),
    |t| Ok(dashed_calendar_date(t)),
    |t| Ok(with_optional_plus(t, compact_calendar_date)),
    |t| Ok(with_optional_plus(t, year_month_date)),
    |t| Ok(with_optional_plus(t, compact_year_month_date)),
    |t| Ok(with_optional_plus(t, year_alone_date)),
    dashed_week_date,
    compact_week_alone_date,
    compact_week_date,
    |t| Ok(with_optional_plus(t, ordinal_date)),
    |t| Ok(with_optional_plus(t, compact_ordinal_date)),
];

/// The flexible ladder's entry: the one walk over [`DATE_FORMS`] the
/// date decode owns — the strict dashed read first
/// ([`parse::decode_strict_date`]'s, chrono-then-civil), this ladder
/// the fall-through for every other spelling. Every row reads the
/// written spelling — the sign-free fixed-width ones through
/// [`with_optional_plus`], whose stripped twin carries the optional
/// `+` those rows' own grammars take no account of. The part this
/// ladder sees is the one split's ([`parse::split_date_time`]'s) date
/// part, its edges already declined there; the whole-literal entry has
/// no surrounding whitespace ([`parse::parse_iso`]'s rule rejected
/// it).
pub(super) fn parse_date_flexible(s: &str) -> Result<Option<NaiveDate>> {
    for form in DATE_FORMS {
        if let Some(date) = form(s)? {
            return Ok(Some(date));
        }
    }
    Ok(None)
}

/// The week spellings' shared field read — the tail the week rows of
/// [`DATE_FORMS`] hand here beyond their `W`, under the reference
/// engine's own tail grammar (live-verified 2026.10.1): a week of one
/// or two digits, a day-of-week of exactly one digit, the day absent
/// meaning Monday. Digit runs only — `str`'s own integer parse would
/// admit a leading sign (`2026W+1` as week 1). The week is read before
/// the day, as the reference engine reads it: an invalid week declines
/// to the kind's unparseable text whatever the day, and a day digit
/// outside 1..=7 on a valid week is the reference engine's
/// invalid-argument rejection ([`check_day_of_week_value`], the map
/// constructors' range check) — never a weekday `weekday_from_i`'s
/// total map would wrap (`2026W010` is no Sunday) and never
/// unparseable text.
fn week_date_from(year: i32, week_part: &str, day_part: Option<&str>) -> Result<Option<NaiveDate>> {
    if !(1..=2).contains(&week_part.len()) || !week_part.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(None);
    }
    let day = match day_part {
        None => 1,
        Some(d) => match d.as_bytes() {
            [digit @ b'0'..=b'9'] => i64::from(digit - b'0'),
            _ => return Ok(None),
        },
    };
    let Some(week) = week_part.parse().ok() else {
        return Ok(None);
    };
    // The constructor is total over the weekday (`weekday_from_i`
    // wraps), so it declines exactly on an invalid week — before the
    // day's range is read.
    let Some(date) = date_from_week(year, week, weekday_from_i(day)).ok() else {
        return Ok(None);
    };
    check_day_of_week_value(day)?;
    Ok(Some(date))
}

/// The dashed week row of [`DATE_FORMS`] — `±YYYY-Www[-D]`, the year
/// segment's trailing `-` its own separator. The year part reaches the
/// one admission ([`admissible_year`], the literal seam's strict
/// widths) in the same sign-bearing shape [`parse_dashed_calendar`]'s
/// leftmost segment does — the sign is ISO 8601's expanded year, kept
/// (live-verified 2026.10.1: the reference engine parses `+2024-W01-1`,
/// the short `+999-W01-1` — to 0998-12-31, week one of an ISO year
/// that begins the previous December — `-0001-W01` and `+10000-W01`,
/// and answers its unparseable-text rejection for `10000-W01`,
/// `999-W01` and the ten-digit zero-padded `+0000002024-W01-1`), where
/// unsigned is exactly four digits. The stored decode never reaches
/// the week rows: a stored value spells the canonical dashed calendar
/// form the civil walk reads.
fn dashed_week_date(s: &str) -> Result<Option<NaiveDate>> {
    let Some((year_segment, tail)) = s.split_once('W') else {
        return Ok(None);
    };
    let Some(year) = year_segment
        .strip_suffix('-')
        .and_then(|year_part| admissible_year(year_part, YearRule::Strict))
        .and_then(|year| i32::try_from(year).ok())
    else {
        return Ok(None);
    };
    // The dashed tail carries its own `-` separator between the
    // fields.
    let (week_part, day_part) = match tail.split_once('-') {
        Some((week_part, day_part)) => (week_part, Some(day_part)),
        None => (tail, None),
    };
    week_date_from(year, week_part, day_part)
}

/// The compact week-alone row of [`DATE_FORMS`] — `YYYYWww`, no
/// separator, no day: the tail is the week alone, one or two digits.
/// The year keeps the signed expanded year through the one admission
/// ([`admissible_year`]) — the reference engine's own grammar
/// (live-verified 2026.10.1 and 2026.10.2: `+0999W01` parses there to
/// 0998-12-31, `-0001W01` to -0001-01-04, and the in-range `+2022W01`
/// to 2022-01-03), the same sign the dashed spelling carries.
fn compact_week_alone_date(t: &str) -> Result<Option<NaiveDate>> {
    let Some((year_part, tail)) = t.split_once('W') else {
        return Ok(None);
    };
    let Some(year) =
        admissible_year(year_part, YearRule::Strict).and_then(|year| i32::try_from(year).ok())
    else {
        return Ok(None);
    };
    week_date_from(year, tail, None)
}

/// The compact week-date row of [`DATE_FORMS`] — `YYYYWwwD`, no
/// separator, a day digit present: the tail's width is the shape,
/// exactly three, the week's two then the day's one. This spelling's
/// year is unsigned and exactly four digits, proven before any read:
/// the reference engine rejects a sign on it entirely
/// (live-verified 2026.10.1 and 2026.10.2 — `+2026W011`, `+2015W011`,
/// the far `+10000W011` and the negative `-0001W011` all answer its
/// unparseable-text rejection there), the sign belonging to the
/// week-alone and dashed spellings beside it, never this one — and
/// four digits is the one admission's own unsigned width
/// ([`admissible_year`]'s unsigned branch), stated here as the row's
/// digit guard the way the completion rows state theirs.
fn compact_week_date(t: &str) -> Result<Option<NaiveDate>> {
    let Some((year_part, tail)) = t.split_once('W') else {
        return Ok(None);
    };
    if tail.len() != 3 || year_part.len() != 4 || !year_part.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(None);
    }
    let Some(year) = year_part.parse().ok() else {
        return Ok(None);
    };
    let (Some(week_part), Some(day_part)) = (tail.get(..2), tail.get(2..)) else {
        return Ok(None);
    };
    week_date_from(year, week_part, Some(day_part))
}

/// The dashed ordinal date row of [`DATE_FORMS`] — `YYYY-DDD`, the
/// year's day: the day slot a three-digit run, the year slot the same
/// four characters the year-month slot reads — the reference engine's
/// expanded year, the sign reading out of the slot (live-verified
/// 2026.10.2: `date('+216-366')` answers 0216-12-31 and
/// `date('-216-366')` -0216-12-31 there; the day's own value is its
/// own rejection — day 366 of the non-leap +999 answers 22000, a
/// different code than the format family).
fn ordinal_date(s: &str) -> Option<NaiveDate> {
    let (y, d) = s.split_once('-')?;
    if y.len() == 4 && d.len() == 3 && d.bytes().all(|b| b.is_ascii_digit()) {
        return NaiveDate::from_yo_opt(y.parse().ok()?, d.parse().ok()?);
    }
    None
}

/// The compact ordinal date row of [`DATE_FORMS`] — `YYYYDDD`, the
/// year's day, read through the dashed row's own decode
/// ([`ordinal_date`]'s, the canonical form's).
fn compact_ordinal_date(s: &str) -> Option<NaiveDate> {
    (s.len() == 7 && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| ordinal_date(&format!("{}-{}", &s[..4], &s[4..])))
        .flatten()
}
