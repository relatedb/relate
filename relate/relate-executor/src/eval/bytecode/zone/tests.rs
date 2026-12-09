//! The zone-bound entailment differential (ADR-0734): the batch filter's
//! skip, the aggregate sink's zone fold and the bytecode zone check all
//! decide from the one bound comparison in [`super::compare_bounds`]. This
//! runs the three over the same zones and bounds — every comparison operator,
//! cross-kind constants, a NaN constant, a null constant, null-bearing zones,
//! and a zone the statistics voided (a NaN in a Float column) — and pins
//! their mutual agreement plus soundness against the concrete row truth.

use std::sync::Arc;

use relate_core::Value;
use relate_ir::{BinaryOp, Expr, UnaryOp};
use relate_names::{SmallName, Token};

use crate::eval::binary_pure;
use crate::eval::bytecode::NodeBytecode;
use crate::eval::ValueScope;
use crate::exec::batch::zone_proves_no_match;
use crate::exec::chunk::{Column, ColumnZone};
use crate::exec::columnar_agg::zone_entails;

use super::proves_no_match as bytecode_proves_no_match;

/// The six comparison operators the zone speaks to.
const OPS: [BinaryOp; 6] = [
    BinaryOp::Eq,
    BinaryOp::Neq,
    BinaryOp::Lt,
    BinaryOp::Gt,
    BinaryOp::Lte,
    BinaryOp::Gte,
];

fn string(text: &str) -> Value {
    Value::String(Arc::from(text))
}

/// A single-comparison program over `n.k`, negated or not: the bytecode zone
/// check's subject. Its one constant is the comparison's bound.
fn cmp_code(op: BinaryOp, negate: bool) -> NodeBytecode {
    let var = SmallName::from("n");
    let prop = Expr::Property {
        expr: Box::new(Expr::Variable("n".into())),
        key: "k".into(),
        key_id: Token::Unresolved,
    };
    let cmp = Expr::Binary {
        op,
        left: Box::new(prop),
        right: Box::new(Expr::Int(0)),
    };
    let pred = if negate {
        Expr::Unary {
            op: UnaryOp::Not,
            expr: Box::new(cmp),
        }
    } else {
        cmp
    };
    NodeBytecode::compile_entries_and_exprs_in_scope(Some(&var), [], [&pred], ValueScope::none())
        .expect("a single comparison compiles")
}

/// The zone columns the differential runs over: each typed kind, a
/// null-bearing zone, a single-value zone, a NaN-voided Float zone, an
/// all-null zone, and a mixed-kind column's fallback (no bounds).
fn zones() -> Vec<(&'static str, Vec<Value>)> {
    vec![
        (
            "int gaps",
            vec![Value::Int(1), Value::Int(5), Value::Int(10)],
        ),
        (
            "int with null",
            vec![Value::Int(1), Value::Int(5), Value::Null, Value::Int(10)],
        ),
        ("int single", vec![Value::Int(7)]),
        ("float", vec![Value::Float(1.5), Value::Float(2.5)]),
        (
            "float NaN voids bounds",
            vec![Value::Float(1.0), Value::Float(f64::NAN), Value::Float(3.0)],
        ),
        ("string", vec![string("a"), string("m"), string("z")]),
        ("bool", vec![Value::Bool(false), Value::Bool(true)]),
        ("all null", vec![Value::Null, Value::Null]),
        ("mixed fallback", vec![Value::Int(1), string("m")]),
    ]
}

/// The comparison constants: matching kinds, cross-kind pairs, a NaN and a
/// null.
fn bounds() -> Vec<(&'static str, Value)> {
    vec![
        ("int inside", Value::Int(3)),
        ("int on a gap", Value::Int(7)),
        ("int below", Value::Int(0)),
        ("float cross-family", Value::Float(2.5)),
        ("NaN", Value::Float(f64::NAN)),
        ("infinity", Value::Float(f64::INFINITY)),
        ("string match", string("m")),
        ("string cross-kind", string("aaa")),
        ("bool cross-kind", Value::Bool(true)),
        ("null", Value::Null),
    ]
}

fn zone_of(values: &[Value]) -> ColumnZone {
    Column::from_values(values).zone().clone()
}

/// The row truth: each non-null value through the engine's own comparison.
fn row_truths(values: &[Value], op: BinaryOp, bound: &Value) -> Vec<Value> {
    values
        .iter()
        .map(|value| {
            if value.is_null() {
                Value::Null
            } else {
                binary_pure(None, op, value.clone(), bound.clone())
                    .expect("comparison operators cannot error")
            }
        })
        .collect()
}

/// The statistics path's differential (ADR-0734 B2): a string zone built
/// through [`ColumnZone::from_stats`] — the column source's constructor, whose
/// bounds are the writer's 64-byte truncation, not the values — never prunes a
/// group that holds a matching row. The dangerous shape is the collapsed pair:
/// both bounds truncate to the same prefix, so an inequality against that
/// prefix is true for every row, while a point reading of the bounds would
/// prune the group.
#[test]
fn stats_string_bounds_never_prune_a_matching_row() {
    let prefix = "p".repeat(70);
    let truncated = string(&prefix[..64]);
    let values = [
        string(&format!("{prefix}a")),
        string(&format!("{prefix}b")),
        string(&format!("{prefix}z")),
    ];
    let collapsed = ColumnZone::from_stats(0, Some(truncated.clone()), Some(truncated.clone()));
    // The writer rounds the truncated maximum up, so its own pair separates;
    // the collapsed pair is the shape a bounds-only reader cannot tell apart.
    let separated = ColumnZone::from_stats(
        0,
        Some(truncated.clone()),
        Some(string(&format!("{}q", &prefix[..63]))),
    );
    let constants = [
        ("the truncated bound", truncated.clone()),
        ("a value", values[1].clone()),
        ("below the prefix", string(&"o".repeat(64))),
        ("above the prefix", string(&"q".repeat(64))),
    ];
    let folded = Column::from_values(&values);
    assert!(
        folded.zone().bounds_exact(),
        "a zone folded from the values says so"
    );
    for zone in [collapsed, separated] {
        assert!(
            !zone.bounds_exact(),
            "a statistics zone's bounds are not the values"
        );
        let column = Column::from_values_with_zone(&values, zone);
        let zone = column.zone().clone();
        for (constant, bound) in &constants {
            for op in OPS {
                let case = format!("{constant} / {op:?}");
                let truths = row_truths(&values, op, bound);
                let any_true = truths.iter().any(|value| value.truthy() == Some(true));
                let all_true =
                    !truths.is_empty() && truths.iter().all(|value| value.truthy() == Some(true));

                let batch_skip = zone_proves_no_match(op, &zone, bound);
                assert!(
                    !batch_skip || !any_true,
                    "a group holding a matching row was pruned: {case}"
                );
                let bytecode_skip = bytecode_proves_no_match(
                    &cmp_code(op, false),
                    std::slice::from_ref(&Some(bound.clone())),
                    std::slice::from_ref(&Some(zone.clone())),
                );
                assert_eq!(
                    batch_skip, bytecode_skip,
                    "the batch filter and the bytecode zone check diverge: {case}"
                );
                assert!(
                    !zone_entails(op, bound, &zone) || all_true,
                    "a group was entailed without every row matching: {case}"
                );
            }
        }
    }
}

#[test]
fn zone_bound_entailment_agrees_across_consumers() {
    for (zone_name, values) in zones() {
        let zone = zone_of(&values);
        for (bound_name, bound) in bounds() {
            for op in OPS {
                let case = format!("{zone_name} / {bound_name} / {op:?}");
                let truths = row_truths(&values, op, &bound);
                let any_true = truths.iter().any(|value| value.truthy() == Some(true));
                let all_true =
                    !truths.is_empty() && truths.iter().all(|value| value.truthy() == Some(true));

                // The batch filter's skip and the bytecode zone check ask the
                // same question over the same zone, so they answer alike.
                let batch_skip = zone_proves_no_match(op, &zone, &bound);
                let bytecode_skip = bytecode_proves_no_match(
                    &cmp_code(op, false),
                    std::slice::from_ref(&Some(bound.clone())),
                    std::slice::from_ref(&Some(zone.clone())),
                );
                assert_eq!(
                    batch_skip, bytecode_skip,
                    "batch filter and bytecode zone check diverge: {case}"
                );

                // A skip or a fold is a proof over the concrete rows.
                assert!(
                    !batch_skip || !any_true,
                    "a skipped zone holds a matching row: {case}"
                );
                let entails = zone_entails(op, &bound, &zone);
                assert!(
                    !entails || all_true,
                    "an entailed zone holds a non-true row: {case}"
                );

                // The aggregate's dual answer is the bytecode check on the
                // negated predicate, gated by the fold's null rule: no pair
                // false, some pair true, and no null row.
                let not_skip = bytecode_proves_no_match(
                    &cmp_code(op, true),
                    std::slice::from_ref(&Some(bound.clone())),
                    std::slice::from_ref(&Some(zone.clone())),
                );
                assert_eq!(
                    entails,
                    !zone.null_present() && !batch_skip && not_skip,
                    "the aggregate sink and the bytecode zone check diverge: {case}"
                );
            }
        }
    }
}
