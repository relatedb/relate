//! Shared builders for the temporal unit tests.

use std::collections::BTreeMap;

/// The reference instant the epoch-map constructor tests and the epoch
/// accessor tests round-trip through each other: 469020674645 ms =
/// 1984-11-11T11:31:14.645Z.
pub(super) const EPOCH_REF_MILLIS: i64 = 469_020_674_645;
/// The same reference instant in whole seconds.
pub(super) const EPOCH_REF_SECONDS: i64 = 469_020_674;

use chrono::{NaiveDate, NaiveDateTime, NaiveTime};

use super::Temporal;
use crate::Value;

/// A UTC naive datetime from its components — the clock tests' instant
/// builder, so the pin block is written once.
pub(super) fn naive_utc(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> NaiveDateTime {
    NaiveDate::from_ymd_opt(year, month, day)
        .and_then(|date| date.and_hms_opt(hour, minute, second))
        .expect("a valid test instant")
}

/// The truncation tests' reference date, 2017-11-11.
pub(super) fn ref_date() -> Temporal {
    Temporal::Date(NaiveDate::from_ymd_opt(2017, 11, 11).expect("a valid test date"))
}

/// The truncation tests' reference time of day, 12:31:14 (local).
pub(super) fn ref_time() -> Temporal {
    Temporal::LocalTime(NaiveTime::from_hms_opt(12, 31, 14).expect("a valid test time"))
}

/// A `Value::Map` from `(key, value)` pairs — the one component-map builder
/// the constructor and duration tests share.
pub(super) fn component_map(entries: &[(&str, Value)]) -> Value {
    Value::Map(
        entries
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect::<BTreeMap<_, _>>()
            .into(),
    )
}

/// A duration from its ISO spelling — the one duration builder the
/// component tests share, so no test hand-rolls the constructor call.
pub(super) fn duration(iso: &str) -> Temporal {
    super::construct_duration(Some(&Value::String(iso.into())))
        .expect("a valid ISO duration spelling")
}

/// The whole-string whitespace shapes the surrounding-whitespace rule
/// rejects — a leading space, a trailing one, both, a leading tab, a
/// trailing newline — the one shape vocabulary the parse and duration
/// tests iterate, so the rule's rejection set is spelled once.
pub(super) fn padded_forms(sample: &str) -> [String; 5] {
    [
        format!(" {sample}"),
        format!("{sample} "),
        format!(" {sample} "),
        format!("\t{sample}"),
        format!("{sample}\n"),
    ]
}
