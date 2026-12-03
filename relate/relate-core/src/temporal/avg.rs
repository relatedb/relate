//! avg()'s duration construction — the one module owning the four
//! component running averages the aggregate keeps and the fold that
//! answers from them. The reference engine's `AvgFunction` maintains
//! running averages of a duration's months, days, seconds and
//! sub-second nanoseconds separately (`avg += (value - avg) / count`
//! per component) and answers through
//! `DurationValue.approximate(...).normalize()` — the approximate
//! chain every tier of which truncates toward zero with its fraction
//! carried down one tier, plus an avg-only whole-days normalize that
//! keeps the days/seconds split a duration was spelled with (the
//! `mul`/`div` chain in [`super::arith::scale_duration`] does not
//! normalize, and neither does the reference engine's `*`/`/`).
//!
//! The lane recurrence itself — how the means advance per offer and
//! merge per morsel — is the avg aggregate's own policy and lives in
//! the executor's sum/avg accumulator; this module owns the lanes'
//! shape ([`DurationAverages`], their read off a stored duration, and
//! the fold into the stored triple.

use super::arith::duration_fields;
use super::{
    range_err, saturating_trunc_i64, split_seconds, Temporal, AVG_NANOS_PER_MONTH, NANOS_PER_DAY,
    NANOS_PER_SECOND, SECONDS_PER_DAY,
};
use crate::Result;

/// avg()'s duration lanes: the months, days, seconds and sub-second
/// nanoseconds of a duration as the four `f64` images the reference
/// engine's `AvgFunction` keeps running averages of (its own
/// `duration.get(ChronoUnit.MONTHS/DAYS/SECONDS/NANOS)` casts to
/// double). One type holds both sides of that aggregate:
/// [`DurationAverages::of`] fills it from one offered duration (the
/// `n == 1` form of its own average), the accumulator's field-wise
/// running means live in it, and [`average_duration`] folds it into
/// the stored triple. The lane fields are private to this module, so
/// [`Self::zip`], the reads and the fold really are the only
/// lane-order spellings anywhere.
#[derive(Clone, Copy, Default)]
pub struct DurationAverages {
    months: f64,
    days: f64,
    seconds: f64,
    nanos: f64,
}

impl DurationAverages {
    /// The tests' one lane fixture: the four running averages as a
    /// literal, in the module's own vocabulary — the only spelling of
    /// the order outside the reads, the fold and [`Self::zip`], and it
    /// lives inside the module.
    #[cfg(test)]
    pub(crate) fn lanes(months: f64, days: f64, seconds: f64, nanos: f64) -> Self {
        Self {
            months,
            days,
            seconds,
            nanos,
        }
    }

    /// The tests' one lane read: the four averages as a tuple, in the
    /// same order — the read twin of [`Self::lanes`].
    #[cfg(test)]
    pub(crate) fn lane_values(self) -> (f64, f64, f64, f64) {
        (self.months, self.days, self.seconds, self.nanos)
    }

    /// One duration's components as its four lane images: the stored
    /// months and days, and the total nanoseconds through the one floored
    /// seconds split ([`split_seconds`]) — Neo4j's `get(SECONDS)` and
    /// `get(NANOS)` pair — each cast to `f64` the way the reference
    /// engine casts its `long` fields.
    pub fn of(t: &Temporal) -> Result<Self> {
        let f = duration_fields(t)?;
        Ok(Self::from_fields(f.months, f.days, f.nanos))
    }

    /// [`Self::of`] over a duration's already-extracted fields — the
    /// total lane read, with no variant check: a caller that has matched
    /// the `Duration` variant reads the lanes without re-proving it.
    /// Public because the fields are private — this, [`Self::of`] and
    /// [`Self::zip`] are the whole surface.
    pub fn from_fields(months: i64, days: i64, nanos: i128) -> Self {
        let (seconds, nanos) = split_seconds(nanos);
        Self {
            months: months as f64,
            days: days as f64,
            seconds: seconds as f64,
            nanos: nanos as f64,
        }
    }

    /// The one lane-wise seam: `f` applied to each of the four component
    /// lanes of `self` and `other` — the single place the lane order
    /// lives, so the accumulator's offer and merge recurrences (and any
    /// later lane-wise policy) cannot drift apart or re-spell the order
    /// field by field.
    pub fn zip(self, other: Self, f: impl Fn(f64, f64) -> f64) -> Self {
        Self {
            months: f(self.months, other.months),
            days: f(self.days, other.days),
            seconds: f(self.seconds, other.seconds),
            nanos: f(self.nanos, other.nanos),
        }
    }
}

/// avg()'s answer over durations: the four component running averages
/// ([`DurationAverages`]) folded into the stored triple through the
/// reference engine's own two steps — `DurationValue.approximate` (every
/// tier truncates toward zero, its fraction carried down one tier as
/// nanoseconds) and the avg-only `normalize()` that folds whole days out
/// of the seconds lane, so the answer keeps the days/seconds split the
/// inputs were spelled with: averaging `[P1D, PT36H]` answers `P1DT6H`,
/// where scaling the accumulated sum by `1/n`
/// ([`super::arith::scale_duration`], the `mul`/`div` chain, which does
/// **not** normalize) collapses the same total to `PT30H`.
/// `duration * n` and `duration / n` are unchanged — the normalize step
/// is avg's alone.
///
/// This is the second spelling of the approximate chain beside
/// [`super::exact::DurationTiers::finish`], and the spellings differ on
/// purpose: the tiers fold exact integer lanes (keeping parse/construct
/// counts above `2^53` exact), while avg folds four `f64` running
/// averages whose reference chain truncates each double on its own — an
/// exact lane would re-round the seconds average through a
/// seconds×10⁹ product the reference never takes.
pub fn average_duration(a: DurationAverages) -> Result<Temporal> {
    // approximate: months → days → seconds → nanos, each tier's fraction
    // becoming the next tier's nanosecond image and every whole part
    // cast through the one saturating-trunc seam.
    let months = saturating_trunc_i64(a.months)?;
    let month_fraction_nanos = AVG_NANOS_PER_MONTH * (a.months - months as f64);
    let days = a.days + month_fraction_nanos / NANOS_PER_DAY as f64;
    let days_whole = saturating_trunc_i64(days)?;
    let day_fraction_nanos = NANOS_PER_DAY as f64 * (days - days_whole as f64);
    let seconds = a.seconds + day_fraction_nanos / NANOS_PER_SECOND as f64;
    let seconds_whole = saturating_trunc_i64(seconds)?;
    let second_fraction_nanos = NANOS_PER_SECOND as f64 * (seconds - seconds_whole as f64);
    let nanos = saturating_trunc_i64(a.nanos + second_fraction_nanos)?;
    // `duration(months, days, seconds, nanos)` — the one assembly seam.
    // Its nanosecond sign fixup only re-splits the total, so one checked
    // i128 total-nanoseconds is the same stored value.
    let mut total_nanos = i128::from(seconds_whole)
        .checked_mul(NANOS_PER_SECOND)
        .and_then(|total| total.checked_add(i128::from(nanos)))
        .ok_or_else(range_err)?;
    // normalize: whole days out of the seconds lane, avg's own step. The
    // seam leaves the sub-second lane inside [0, NANOS_PER_SECOND), so
    // only the seconds fold can fire — and it folds positive spillover
    // only, as the reference does: a negative average keeps its seconds
    // lane (`avg` of `[-P1D, -PT36H]` is `PT-30H`, not `-P1DT6H`).
    let (seconds, _) = split_seconds(total_nanos);
    let mut days = days_whole;
    if seconds >= SECONDS_PER_DAY {
        let extra_days = i64::try_from(seconds / SECONDS_PER_DAY).map_err(|_| range_err())?;
        days = days.checked_add(extra_days).ok_or_else(range_err)?;
        // The folded total is the assembled one minus the whole days just
        // taken out of the seconds lane — one checked step, no re-join.
        total_nanos = total_nanos
            .checked_sub(i128::from(extra_days) * NANOS_PER_DAY)
            .ok_or_else(range_err)?;
    }
    Temporal::duration_checked(months, days, total_nanos)
}
