//! The duration-component arithmetic shared by the ISO numeral parser
//! ([`super::duration`]), the map constructor ([`super::construct`]) and
//! the duration-pattern parser ([`super::duration_pattern`]): a checked
//! `i128` integer sum plus an `f64` fractional remainder, folded into the
//! stored triple by [`DurationTiers::finish`] (Neo4j's
//! `DurationValue.approximate` chain over exact integer lanes). Duration
//! scaling ([`super::arith::scale_duration`]) runs the stored triple
//! through [`approximate`], the same chain over four `double` components.
//!
//! The integer sum keeps components above 2^53 exact; the fold's `long`
//! casts truncate, dropping a sub-nanosecond remainder instead of rounding
//! it.

use crate::{Error, Result, Value};

use super::{
    f64_to_i128_range, f64_to_i64_range, range_err, saturating_trunc_i64, saturating_trunc_i64_or,
    split_seconds, AVG_NANOS_PER_MONTH, NANOS_PER_DAY, NANOS_PER_SECOND,
};

/// One duration field's number, keeping an integer exact: `as_number`
/// promotes an `Int` to `f64` (losing every digit above 2^53), which
/// `duration({seconds: 9223372036854775807})` must not do.
#[derive(Clone, Copy)]
pub(super) enum ExactNumber {
    Int(i128),
    Float(f64),
}

impl ExactNumber {
    /// The exact integer contribution, or `None` for a float field — the map
    /// constructor's all-integral split collects these.
    pub(super) fn as_int(&self) -> Option<i128> {
        match self {
            Self::Int(value) => Some(*value),
            Self::Float(_) => None,
        }
    }
}

/// One duration-map entry's number as an [`ExactNumber`]: a field present
/// but not numeric is the typed argument error the constructor uses —
/// never a silent zero contribution (`duration({seconds: '60'})` must not
/// answer `PT0S`).
pub(super) fn exact_number(key: &str, value: &Value) -> Result<ExactNumber> {
    match value {
        Value::Int(v) => Ok(ExactNumber::Int(i128::from(*v))),
        Value::Float(v) => Ok(ExactNumber::Float(*v)),
        _ => Err(Error::argument_error(format!(
            "duration field `{key}` must be a number"
        ))),
    }
}

/// A duration-component accumulator: an exact integer sum plus an `f64`
/// fractional remainder. [`DurationTiers::finish`] folds the tiers into the
/// stored triple.
#[derive(Default)]
pub(super) struct ExactAccumulator {
    whole: i128,
    frac: f64,
}

impl ExactAccumulator {
    /// Add one field's number under its unit `scale`.
    pub(super) fn add(&mut self, number: ExactNumber, scale: i128) -> Result<()> {
        match number {
            ExactNumber::Int(v) => {
                add_exact_nanos(&mut self.whole, v.checked_mul(scale).ok_or_else(range_err)?)
            }
            ExactNumber::Float(v) => self.add_float(v * scale as f64),
        }
    }

    /// Add one parsed numeral's whole part: `whole * scale` exactly. The
    /// grammar applies the numeral's sign before the call, so every add
    /// path here takes a signed value (the same convention as [`Self::add`]).
    pub(super) fn add_whole(&mut self, whole: i128, scale: i128) -> Result<()> {
        add_exact_nanos(
            &mut self.whole,
            whole.checked_mul(scale).ok_or_else(range_err)?,
        )
    }

    /// [`Self::add_whole`] for a pattern component, after the stored-width
    /// check: Neo4j's pattern parser scales each component in a `long`, so
    /// `whole * lane_unit` (the field's unit in its storage lane) must fit
    /// `i64` before the component is summed.
    pub(super) fn add_whole_in_lane(
        &mut self,
        whole: i64,
        scale: i128,
        lane_unit: i128,
    ) -> Result<()> {
        let width = i64::try_from(lane_unit).expect("every lane unit fits i64");
        whole.checked_mul(width).ok_or_else(range_err)?;
        self.add_whole(i128::from(whole), scale)
    }

    /// Add one parsed numeral component: [`Self::add_whole`] for the integer
    /// part, plus the fractional part `frac * scale` through
    /// [`Self::add_float`] — the one unit helper (hour/minute/second and the
    /// week/day tiers alike), with the `f64` scale derived from the integer.
    pub(super) fn add_unit(&mut self, whole: i128, frac: f64, scale: i128) -> Result<()> {
        self.add_whole(whole, scale)?;
        self.add_float(frac * scale as f64)
    }

    /// Add an already-scaled value, splitting it into whole units and a
    /// fractional remainder.
    pub(super) fn add_float(&mut self, value: f64) -> Result<()> {
        let whole_part = value.trunc();
        add_exact_nanos(&mut self.whole, f64_to_i128_range(whole_part)?)?;
        self.frac += value - whole_part;
        Ok(())
    }

    /// The accumulated whole units, range-checked to the `i64` the duration
    /// model stores.
    pub(super) fn whole_i64(&self) -> Result<i64> {
        i64::try_from(self.whole).map_err(|_| range_err())
    }
}

/// Checked addition into an `i128` component accumulator.
pub(super) fn add_exact_nanos(dst: &mut i128, delta: i128) -> Result<()> {
    *dst = dst.checked_add(delta).ok_or_else(range_err)?;
    Ok(())
}

/// The duration triple the temporal family threads — the three
/// user-controlled components of a `Temporal::Duration` under one name,
/// the stored-triple model [`DurationTiers::finish`] folds into and
/// [`super::arith`]'s extraction and combinators consume.
#[derive(Clone, Copy)]
pub(super) struct DurationFields {
    pub(super) months: i64,
    pub(super) days: i64,
    pub(super) nanos: i128,
}

/// The tiers a duration accumulates into. The ISO numeral parser
/// ([`super::duration`]), the map constructor ([`super::construct`]), the
/// duration-pattern parser ([`super::duration_pattern`]) and duration
/// scaling ([`super::arith`]) share one fold, [`Self::finish`], so the stored
/// triple is assembled one way. The nanosecond tier is two lanes, as in
/// Neo4j's `DurationValue`: `seconds` (hours, minutes and seconds) and
/// `sub_second` (milliseconds, microseconds and nanoseconds, the pattern's
/// fraction digits, and scaled stored nanoseconds). Both count in
/// nanoseconds.
#[derive(Default)]
pub(super) struct DurationTiers {
    pub(super) months: ExactAccumulator,
    pub(super) days: ExactAccumulator,
    pub(super) seconds: ExactAccumulator,
    pub(super) sub_second: ExactAccumulator,
}

/// Whole seconds from which the seconds lane no longer fits an `f64`
/// mantissa (2^53): below it the combined-nanosecond fold is exact for
/// every value the corpus pins, from here Neo4j's per-lane double
/// arithmetic is mirrored.
const LANE_MANTISSA_SECONDS: i128 = 1 << 53;

impl DurationTiers {
    /// The stored `(months, days, nanos)` triple, through Neo4j's
    /// `DurationValue.approximate` fold: the month fraction becomes
    /// nanoseconds and joins the day tier, the day fraction joins the
    /// nanosecond tier, and every tier is cast to `long` — truncated toward
    /// zero, never rounded. Pure-integer components take the exact lane
    /// (Neo4j's all-integral split), so counts above 2^53 keep every digit
    /// while a sub-nanosecond remainder is dropped
    /// (`duration({nanoseconds: 1.9})` is `PT0.000000001S`).
    ///
    /// A fractional duration whose seconds lane holds 2^53 seconds or more
    /// folds the lanes apart as Neo4j does (REL8-1164): the seconds lane is
    /// one `double` (ties-to-even, `2^63` saturating to `i64::MAX`) cast to
    /// `long` on its own, and the sub-second lane's nanoseconds join it
    /// only through the seconds remainder.
    pub(super) fn finish(self) -> Result<DurationFields> {
        let fractional = self.months.frac != 0.0
            || self.days.frac != 0.0
            || self.seconds.frac != 0.0
            || self.sub_second.frac != 0.0;
        let whole_nanos = self
            .seconds
            .whole
            .checked_add(self.sub_second.whole)
            .ok_or_else(range_err)?;
        if !fractional {
            return Ok(DurationFields {
                months: self.months.whole_i64()?,
                days: self.days.whole_i64()?,
                nanos: whole_nanos,
            });
        }
        let months = self.months.whole as f64 + self.months.frac;
        let months_whole = months.trunc();
        let month_nanos = AVG_NANOS_PER_MONTH * (months - months_whole);
        let days = self.days.whole as f64 + self.days.frac + month_nanos / NANOS_PER_DAY as f64;
        let days_whole = days.trunc();
        let day_nanos = NANOS_PER_DAY as f64 * (days - days_whole);
        let seconds = day_nanos / NANOS_PER_SECOND as f64;
        let total_nanos = if self.seconds.whole.abs() / NANOS_PER_SECOND >= LANE_MANTISSA_SECONDS {
            self.fold_lanes_apart(seconds)?
        } else {
            let seconds_whole = seconds.trunc();
            let second_nanos = NANOS_PER_SECOND as f64 * (seconds - seconds_whole);
            let nanos =
                whole_nanos as f64 + (self.seconds.frac + self.sub_second.frac) + second_nanos;
            join_seconds_and_nanos(f64_to_i128_range(seconds_whole)?, nanos)?
        };
        Ok(DurationFields {
            months: f64_to_i64_range(months_whole)?,
            days: f64_to_i64_range(days_whole)?,
            nanos: total_nanos,
        })
    }

    /// The total nanoseconds with the seconds lane folded as one `double`
    /// (`day_seconds` is the day fraction's seconds), the way Neo4j's
    /// `approximate` does: the lane's whole seconds are rounded to the
    /// nearest representable `double` before the whole-part cast — the
    /// one saturating-trunc seam, shared with the avg fold — and the
    /// sub-second lane's nanoseconds are cast on their own.
    fn fold_lanes_apart(&self, day_seconds: f64) -> Result<i128> {
        let lane_seconds = self.seconds.whole / NANOS_PER_SECOND;
        let lane_rest = self.seconds.whole % NANOS_PER_SECOND;
        let seconds = lane_seconds as f64
            + (lane_rest as f64 + self.seconds.frac) / NANOS_PER_SECOND as f64
            + day_seconds;
        let seconds_whole = i128::from(saturating_trunc_i64(seconds)?);
        let second_nanos = NANOS_PER_SECOND as f64 * (seconds - seconds_whole as f64);
        let nanos = self.sub_second.whole as f64 + self.sub_second.frac + second_nanos;
        join_seconds_and_nanos(seconds_whole, nanos)
    }
}

/// The four-`f64` lane image of a stored duration triple: months, days,
/// seconds and sub-second nanoseconds as the reference engine reads them
/// (its `get(ChronoUnit.MONTHS/DAYS/SECONDS/NANOS)` casts to `double`).
/// The one lane-image spelling: [`DurationFields::lanes`] reads it off
/// the stored triple, [`DurationLanes::approximate`] folds it back, and
/// lane-wise policies ([`DurationLanes::map`], [`DurationLanes::zip`]) go
/// through its methods, so the lane set is never re-spelled field by
/// field. avg's executor-facing accumulator
/// ([`super::avg::DurationAverages`]) is a newtype over it.
/// Fields are named at every construction site — never a positional
/// literal — so there is no lane-order spelling to drift.
#[derive(Clone, Copy, Default)]
pub(super) struct DurationLanes {
    pub(super) months: f64,
    pub(super) days: f64,
    pub(super) seconds: f64,
    pub(super) nanos: f64,
}

impl DurationLanes {
    /// The one-sided lane-wise primitive: `f` applied to each lane —
    /// scaling's `lane * factor` and any later per-lane policy share it.
    pub(super) fn map(self, f: impl Fn(f64) -> f64) -> Self {
        Self {
            months: f(self.months),
            days: f(self.days),
            seconds: f(self.seconds),
            nanos: f(self.nanos),
        }
    }

    /// The two-sided lane-wise seam: `f` applied to each lane of `self`
    /// and `other` — avg's offer and merge recurrences run through it
    /// (via [`super::avg::DurationAverages`]), so the lane set is never
    /// re-spelled field by field.
    pub(super) fn zip(self, other: Self, f: impl Fn(f64, f64) -> f64) -> Self {
        Self {
            months: f(self.months, other.months),
            days: f(self.days, other.days),
            seconds: f(self.seconds, other.seconds),
            nanos: f(self.nanos, other.nanos),
        }
    }

    /// Neo4j's `DurationValue.approximate` chain, op for op: each lane
    /// arrives as one `double`, its whole part takes the truncating
    /// `safeDoubleToLong` cast ([`saturating_trunc_i64`]), and the
    /// fractional remainder cascades into the next smaller unit — months
    /// → days → seconds → nanos — with the sub-nanosecond remainder
    /// dropped by the final cast. Duration scaling
    /// ([`super::arith::scale_duration`]) folds the stored triple through
    /// it; the parsers keep [`DurationTiers`]'s exact integer lanes
    /// instead, so a parsed numeral above 2^53 stays exact — a luxury a
    /// scaling factor never has, every scaled component being a `double`
    /// in the reference engine.
    ///
    /// Distinct from [`DurationTiers::finish`]'s fractional path on
    /// purpose: that fold keeps the exact-lane sum in one nanosecond
    /// `double`, while this one carries seconds in seconds — the unit the
    /// reference engine's `mul`/`div` scales in, so a large factor never
    /// rounds a nanosecond total above 2^53.
    pub(super) fn approximate(self) -> Result<DurationFields> {
        self.approximate_or(&range_err)
    }

    /// [`DurationLanes::approximate`] with the caller's out-of-range
    /// error for a lane whose whole part leaves the `i64` range
    /// ([`saturating_trunc_i64_or`]) — scaling's multiply/divide sentence.
    pub(super) fn approximate_or(self, out_of_range: &dyn Fn() -> Error) -> Result<DurationFields> {
        let whole = |v: f64| saturating_trunc_i64_or(v, out_of_range);
        let months_whole = whole(self.months)?;
        let month_nanos = AVG_NANOS_PER_MONTH * (self.months - months_whole as f64);
        let days = self.days + month_nanos / NANOS_PER_DAY as f64;
        let days_whole = whole(days)?;
        let day_nanos = NANOS_PER_DAY as f64 * (days - days_whole as f64);
        let seconds = self.seconds + day_nanos / NANOS_PER_SECOND as f64;
        let seconds_whole = whole(seconds)?;
        let second_nanos = NANOS_PER_SECOND as f64 * (seconds - seconds_whole as f64);
        let nanos_whole = whole(self.nanos + second_nanos)?;
        // `seconds * 1e9 + nanos` cannot leave `i128` (both lanes are
        // `i64`), and the Euclidean split the readers share re-normalizes
        // a nanos count past one second — the reference engine's
        // `newDuration` fold.
        Ok(DurationFields {
            months: months_whole,
            days: days_whole,
            nanos: i128::from(seconds_whole) * NANOS_PER_SECOND + i128::from(nanos_whole),
        })
    }
}

impl DurationFields {
    /// The stored triple as its four-`f64` lane image: the total
    /// nanoseconds through the one floored seconds split
    /// ([`split_seconds`]) — the reference engine's seconds/sub-second
    /// field pair — each component cast to `f64` the way the reference
    /// engine casts its `long` fields.
    pub(super) fn lanes(self) -> DurationLanes {
        let (seconds, nanos) = split_seconds(self.nanos);
        DurationLanes {
            months: self.months as f64,
            days: self.days as f64,
            seconds: seconds as f64,
            nanos: nanos as f64,
        }
    }
}

/// The total nanoseconds of `seconds_whole` whole seconds plus `nanos`
/// (truncated toward zero, the way Neo4j's `(long)` cast drops the
/// sub-nanosecond remainder), a typed range error when either the
/// truncation or the sum leaves the representable range.
fn join_seconds_and_nanos(seconds_whole: i128, nanos: f64) -> Result<i128> {
    let nanos_whole = f64_to_i128_range(nanos.trunc())?;
    seconds_whole
        .checked_mul(NANOS_PER_SECOND)
        .and_then(|total| total.checked_add(nanos_whole))
        .ok_or_else(range_err)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The month fraction becomes days, the day fraction becomes
    /// nanoseconds, and each tier truncates: `duration({months: 1.5})` is
    /// `P1M15DT5H14M33S` (live Neo4j 2026.10.1).
    #[test]
    fn float_components_fold_down_tiers() {
        let mut tiers = DurationTiers::default();
        tiers.months.add(ExactNumber::Float(1.5), 1).unwrap();
        let f = tiers.finish().unwrap();
        assert_eq!((f.months, f.days), (1, 15));
        assert_eq!(f.nanos, (5 * 3600 + 14 * 60 + 33) * 1_000_000_000);
    }

    /// The sub-nanosecond remainder is dropped, as Neo4j's `(long)` cast
    /// does — rounding it would answer `PT0.000000002S` for
    /// `duration({nanoseconds: 1.9})`.
    #[test]
    fn nanosecond_fold_truncates_like_neo4j_long_cast() {
        let mut tiers = DurationTiers::default();
        tiers.sub_second.add_float(1.9).unwrap();
        assert_eq!(tiers.finish().unwrap().nanos, 1);
    }

    #[test]
    fn exact_integers_above_f64_precision_survive() {
        let mut tiers = DurationTiers::default();
        tiers
            .seconds
            .add(ExactNumber::Int(i128::from(i64::MAX)), NANOS_PER_SECOND)
            .unwrap();
        assert_eq!(
            tiers.finish().unwrap().nanos,
            i128::from(i64::MAX) * 1_000_000_000
        );
    }
}
