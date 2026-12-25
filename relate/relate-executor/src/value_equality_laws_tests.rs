//! Equality laws over `Value` (verification gate P1, the bug-corpus gap
//! behind B437): one generated pair of values, every equality the engine
//! computes on it, and the laws that tie them together.
//!
//! The engine spells "are these two values the same" four ways — `=`
//! (`Value::cypher_eq`, three-valued), its two-valued core
//! (`Value::eq_non_null`), the `ORDER BY` order (`Value::order_by_cmp`) and
//! the `DISTINCT`/`GROUP BY` key (`GroupKey`) — and each spelling has its own
//! arm per value kind. A kind whose arms disagree is a wrong-result bug no
//! per-kind test sees until someone writes that kind's test (B437: a path's
//! `=` compared stored properties, so a NaN property made a path unequal to
//! itself). The laws, over a fixed-seed generated population:
//!
//! 1. `eq_non_null(a, b)` implies `order_by_cmp(a, b) == Equal`, always; the
//!    converse holds for every pair `=` can decide: no NaN float outside a
//!    path's entity properties (NaN is `Equal` to itself in the order and
//!    unequal under `=`), no `null` (`null = null` is not true), and no zoned datetime (the order separates the two
//!    halves of a DST overlap that `=` equates).
//! 2. Reflexivity: `eq_non_null(a, a)`, `cypher_eq(a, a)` and
//!    `order_by_cmp(a, a)` for every value holding no NaN and no `null`.
//! 3. `cypher_eq` agrees with `eq_non_null`: `true` exactly when
//!    `eq_non_null` holds, and a `null`-free pair never answers `null`.
//! 4. The `DISTINCT` key agrees with equality on `null`-free, NaN-free,
//!    offset-or-local pairs (the same pairs law 1 decides): `GroupKey::new(a) == GroupKey::new(b)` exactly
//!    when `eq_non_null(a, b)`.
//!
//! Left out of the pools until the engine decides (REL8-4309): a point with a
//! `-0.0` coordinate, where `=` says equal and the order does not. The
//! `Vector` kind is not drawn yet. A named-zone datetime would break law 1's
//! converse and law 4; the pools draw none, and the `decided` guard keeps
//! that true if one is added.
//!
//! The generators draw from small pools so equal and nearly equal pairs are
//! common (an independent draw over a wide space would almost never pair two
//! equal values and the laws would hold vacuously); every pair is also tried
//! against a clone of its left side and against its numeric twin (every
//! `Int` as the `Float` of the same value). The seed and the case count are
//! fixed: a red run replays on any machine.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{NaiveDate, NaiveDateTime, NaiveTime};
use proptest::prelude::*;
use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
use relate_core::{Node, Path, PointValue, PropertyMap, Relationship, Temporal, Value};

use crate::group_key::GroupKey;

/// The recorded case count: the run asserts it executed exactly this many,
/// so a shrunk budget or an early exit is red, not a silent weaker gate.
const CASES: u32 = 6000;
/// The fixed seed of the run (any machine replays the same population).
const SEED: u64 = 0x5eed_0437;

/// The 32-byte ChaCha seed: [`SEED`]'s eight bytes four times over, so every
/// byte of the recorded seed takes effect.
fn seed_bytes() -> [u8; 32] {
    let mut bytes = [0u8; 32];
    for chunk in bytes.chunks_mut(8) {
        chunk.copy_from_slice(&SEED.to_le_bytes());
    }
    bytes
}

fn props(entries: &[(&str, Value)]) -> Arc<PropertyMap> {
    Arc::new(PropertyMap::from_entries(
        entries
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect(),
    ))
}

/// Property bags a node, relationship or path element can carry: empty, a
/// plain value, and a stored NaN (the B437 trigger).
fn prop_bag() -> impl Strategy<Value = Arc<PropertyMap>> {
    prop_oneof![
        Just(props(&[])),
        Just(props(&[("v", Value::Int(1))])),
        Just(props(&[("v", Value::Float(f64::NAN))])),
    ]
}

fn path_value() -> impl Strategy<Value = Value> {
    (1usize..=3, 0i64..3, prop_bag(), prop_bag()).prop_map(|(len, base, node_props, rel_props)| {
        let nodes: Vec<Node> = (0..len as i64)
            .map(|i| Node::new(base + i, Arc::new(Vec::new()), Arc::clone(&node_props)))
            .collect();
        let rels: Vec<Relationship> = (0..len as i64 - 1)
            .map(|i| {
                Relationship::new(
                    base + 10 + i,
                    base + i,
                    base + i + 1,
                    "R".into(),
                    Arc::clone(&rel_props),
                )
            })
            .collect();
        Value::Path(Arc::new(Path { nodes, rels }))
    })
}

fn date(y: i32, m: u32, d: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, d).expect("a valid pool date")
}

fn time(h: u32, m: u32) -> NaiveTime {
    NaiveTime::from_hms_opt(h, m, 0).expect("a valid pool time")
}

fn temporal_value() -> impl Strategy<Value = Value> {
    let dt = |d: u32, h: u32| NaiveDateTime::new(date(2024, 6, d), time(h, 0));
    prop_oneof![
        (1u32..=2).prop_map(|d| Value::temporal(Temporal::Date(date(2024, 6, d)))),
        (0u32..=1).prop_map(|h| Value::temporal(Temporal::LocalTime(time(h, 0)))),
        (0u32..=1, prop_oneof![Just(0), Just(3600)]).prop_map(|(h, offset)| Value::temporal(
            Temporal::Time {
                time: time(h, 0),
                offset
            }
        )),
        (1u32..=2, 0u32..=1)
            .prop_map(move |(d, h)| Value::temporal(Temporal::LocalDateTime(dt(d, h)))),
        (1u32..=2, 0u32..=1, prop_oneof![Just(0), Just(7200)]).prop_map(move |(d, h, offset)| {
            Value::temporal(Temporal::DateTime {
                utc: dt(d, h),
                offset,
                zone: None,
            })
        }),
        (0i64..=1, 0i64..=1).prop_map(|(months, days)| Value::temporal(Temporal::Duration {
            months,
            days,
            nanos: 0
        })),
    ]
}

fn float_value() -> impl Strategy<Value = Value> {
    prop_oneof![
        Just(0.0),
        Just(-0.0),
        Just(1.0),
        Just(-1.0),
        Just(0.5),
        Just(f64::NAN),
        Just(f64::INFINITY),
        Just(f64::NEG_INFINITY),
        Just(9_007_199_254_740_992.0),
        Just(9_223_372_036_854_775_808.0),
    ]
    .prop_map(Value::Float)
}

fn int_value() -> impl Strategy<Value = Value> {
    prop_oneof![
        Just(0),
        Just(1),
        Just(-1),
        Just(9_007_199_254_740_992),
        Just(9_007_199_254_740_993),
        Just(i64::MAX),
        Just(i64::MIN),
    ]
    .prop_map(Value::Int)
}

fn leaf() -> impl Strategy<Value = Value> {
    prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        int_value(),
        float_value(),
        prop_oneof![Just("a"), Just("b"), Just("")].prop_map(|s| Value::String(s.into())),
        prop_oneof![Just(vec![]), Just(vec![1u8]), Just(vec![1u8, 2])]
            .prop_map(|b| Value::Bytes(Arc::from(b))),
        (0u128..2).prop_map(Value::Uuid),
        temporal_value(),
        prop_oneof![Just((0.0, 0.0)), Just((1.0, 0.0)), Just((1.0, 1.0))]
            .prop_map(|(x, y)| Value::point(PointValue::cartesian_2d(x, y))),
        (0i64..3).prop_map(|id| Value::from_node(Node::new(
            id,
            Arc::new(Vec::new()),
            Arc::new(PropertyMap::new())
        ))),
        (0i64..3).prop_map(|id| Value::from_relationship(Relationship::new(
            id,
            0,
            1,
            "R".into(),
            Arc::new(PropertyMap::new())
        ))),
        path_value(),
    ]
}

fn value() -> impl Strategy<Value = Value> {
    leaf().prop_recursive(2, 12, 3, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..=3).prop_map(|v| Value::List(Arc::new(v))),
            prop::collection::btree_map(prop_oneof![Just("a"), Just("b")], inner, 0..=2).prop_map(
                |m| Value::map(
                    m.into_iter()
                        .map(|(k, v)| (k.to_string(), v))
                        .collect::<BTreeMap<_, _>>()
                )
            ),
        ]
    })
}

/// The pair under test: independent draws, a clone of the left side, or the
/// left side's numeric twin (every `Int` replaced by the `Float` of the same
/// value, so mixed numeric kinds meet inside lists and maps).
fn pair() -> impl Strategy<Value = (Value, Value)> {
    (value(), value(), 0u8..3).prop_map(|(a, b, how)| match how {
        0 => (a, b),
        1 => (a.clone(), a),
        _ => {
            let twin = numeric_twin(&a);
            (a, twin)
        }
    })
}

fn numeric_twin(v: &Value) -> Value {
    match v {
        // Only an `Int` the `Float` holds exactly has a twin: 2^53 + 1 and the
        // `i64` extremes round to a neighbour, which is a different number.
        Value::Int(i) if relate_model::canonical_key::f64_exact_i64(*i as f64) == Some(*i) => {
            Value::Float(*i as f64)
        }
        Value::List(items) => Value::List(Arc::new(items.iter().map(numeric_twin).collect())),
        Value::Map(m) => Value::map(
            m.iter()
                .map(|(k, v)| (k.clone(), numeric_twin(v)))
                .collect::<BTreeMap<_, _>>(),
        ),
        other => other.clone(),
    }
}

/// Visit the value and everything `=` reads through: containers' elements,
/// never a path's entity properties (a path is its node and relationship ids).
fn any_part(v: &Value, f: &impl Fn(&Value) -> bool) -> bool {
    f(v) || match v {
        Value::List(items) => items.iter().any(|x| any_part(x, f)),
        Value::Map(m) => m.iter().any(|(_, x)| any_part(x, f)),
        _ => false,
    }
}

fn has_nan(v: &Value) -> bool {
    any_part(v, &|x| matches!(x, Value::Float(f) if f.is_nan()))
}

fn has_null(v: &Value) -> bool {
    any_part(v, &|x| x.is_null())
}

/// A zoned datetime — an IANA zone is the only kind whose `=` class is wider
/// than its order or its key; the generators draw none, so this is the
/// law's own guard against a pool that grows one.
fn has_named_zone(v: &Value) -> bool {
    any_part(v, &|x| {
        matches!(
            x.as_temporal(),
            Some(Temporal::DateTime { zone: Some(_), .. })
        )
    })
}

fn check(a: &Value, b: &Value) -> Result<(), TestCaseError> {
    let eq = a.eq_non_null(b);
    let order = a.order_by_cmp(b);
    // `=` decides a pair only without NaN (unequal to itself, `Equal` in the
    // order), without `null` (`null = null` is not true, `Equal` in the order)
    // and without a named zone (a DST overlap `=` equates, the order splits).
    let decided = [a, b]
        .iter()
        .all(|v| !has_nan(v) && !has_null(v) && !has_named_zone(v));

    // Law 1: equality implies the order's Equal, and, where `=` decides, back.
    prop_assert!(
        !eq || order == Ordering::Equal,
        "eq_non_null holds but order_by_cmp is {order:?}: {a:?} vs {b:?}"
    );
    if decided {
        prop_assert_eq!(
            eq,
            order == Ordering::Equal,
            "eq_non_null disagrees with order_by_cmp == Equal: {:?} vs {:?}",
            a,
            b
        );
    }

    // Law 2: reflexivity, where the semantics define it.
    for v in [a, b] {
        if !has_nan(v) && !has_null(v) {
            prop_assert!(v.eq_non_null(v), "not reflexive under eq_non_null: {v:?}");
            prop_assert_eq!(
                v.cypher_eq(v),
                Value::Bool(true),
                "not reflexive under cypher_eq: {:?}",
                v
            );
            prop_assert_eq!(
                v.order_by_cmp(v),
                Ordering::Equal,
                "order_by_cmp is not reflexive: {:?}",
                v
            );
        }
    }

    // Law 3: `=` agrees with its two-valued core.
    let ce = a.cypher_eq(b);
    prop_assert_eq!(
        ce == Value::Bool(true),
        eq,
        "cypher_eq {:?} disagrees with eq_non_null {}: {:?} vs {:?}",
        ce,
        eq,
        a,
        b
    );
    if !has_null(a) && !has_null(b) {
        prop_assert_eq!(
            ce.clone(),
            Value::Bool(eq),
            "a null-free pair answered cypher_eq {:?}, eq_non_null {}: {:?} vs {:?}",
            ce,
            eq,
            a,
            b
        );
    }

    // Law 4: the DISTINCT / GROUP BY key tells the same story.
    if decided {
        prop_assert_eq!(
            GroupKey::new(a) == GroupKey::new(b),
            eq,
            "the grouping key disagrees with eq_non_null {}: {:?} vs {:?}",
            eq,
            a,
            b
        );
    }
    Ok(())
}

#[test]
fn equality_spellings_agree_over_the_generated_population() {
    // The case count is the floor the crate's proptests share (ADR-0268 s3):
    // `PROPTEST_CASES` may raise it, never lower it.
    let config = Config {
        failure_persistence: None,
        ..crate::test_support::config_with_floor(CASES)
    };
    let cases = config.cases;
    assert!(cases >= CASES, "the recorded case count is a floor");
    let mut runner = TestRunner::new_with_rng(
        config,
        TestRng::from_seed(RngAlgorithm::ChaCha, &seed_bytes()),
    );
    let ran = std::sync::atomic::AtomicU32::new(0);
    let equal = std::sync::atomic::AtomicU32::new(0);
    let outcome = runner.run(&pair(), |(a, b)| {
        ran.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if a.eq_non_null(&b) {
            equal.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        check(&a, &b)?;
        check(&b, &a)
    });
    if let Err(failure) = outcome {
        panic!("an equality law is broken (seed {SEED:#x}, {cases} cases): {failure}");
    }
    assert_eq!(ran.into_inner(), cases, "the run must execute every case");
    let equal = equal.into_inner();
    eprintln!("{equal} of {cases} generated pairs were equal under eq_non_null");
    assert!(
        equal >= cases / 10,
        "only {equal} of {cases} pairs were equal: the pools no longer pair equal values, so the laws hold vacuously"
    );
}
