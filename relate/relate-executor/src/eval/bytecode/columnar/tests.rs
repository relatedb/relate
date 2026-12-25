//! The columnar predicate domains' own tests: the row-cell evaluator agrees
//! with the scalar `admits` walk on every compiled shape, the zone domain
//! prunes only a group that provably cannot match, and `eval_batch` hands the
//! whole program to the attached store, falling through to the row evaluator
//! on its decline.

use std::collections::BTreeMap;

use relate_core::{NodeId, Value};
use relate_ir::{BinaryOp, Expr, UnaryOp};

use super::super::tests::{make_test_graph, named_tok, var_prop, var_tok};
use super::super::{NodeBytecode, SelectionMask, ZoneAnswer, ZoneCell};
use crate::ctx::ExecCtx;
use crate::eval::ValueScope;
use crate::overlay::ExecGraph;

/// `eval_batch` hands a whole multi-operation program to the attached
/// store's `PropStore::filter` — not only a single comparison — and a
/// decline falls through to the row evaluator with the store-off answers.
#[test]
fn eval_batch_routes_every_program_to_the_store_and_falls_through_on_decline() {
    let (g, ids) = make_test_graph();
    let v = var_tok("n");
    let params = BTreeMap::new();
    let pred = Expr::Binary {
        op: BinaryOp::Or,
        left: Box::new(Expr::Binary {
            op: BinaryOp::Gt,
            left: Box::new(var_prop("n", "age")),
            right: Box::new(Expr::Int(20)),
        }),
        right: Box::new(Expr::Unary {
            op: UnaryOp::Not,
            expr: Box::new(Expr::Binary {
                op: BinaryOp::Eq,
                left: Box::new(var_prop("n", "tag")),
                right: Box::new(Expr::String("beta".into())),
            }),
        }),
    };
    let code = NodeBytecode::compile_entries_and_exprs_in_scope(
        Some(&v),
        std::iter::empty(),
        std::slice::from_ref(&pred),
        ValueScope::none(),
    )
    .expect("the OR/NOT program compiles");

    // The oracle: the same graph with no store attached.
    let plain = ExecGraph::read(&g);
    let ctx = ExecCtx::new(&plain, &params);
    let mut prepared = code.prepare(ctx).unwrap();
    let expected: Vec<bool> = ids
        .iter()
        .map(|&id| prepared.admits(ctx, id).unwrap())
        .collect();

    // A store that carries no key and declines every pushdown: the batch is
    // handed to `PropStore::filter`, and the row evaluator answers it.
    let store = std::sync::Arc::new(crate::graph::test_support::TestStore::default());
    assert!(
        g.attach_prop_store(std::sync::Arc::<crate::graph::test_support::TestStore>::clone(&store))
    );
    let graph = ExecGraph::read(&g);
    let ctx = ExecCtx::new(&graph, &params);
    let mut prepared = code.prepare(ctx).unwrap();
    let mut mask = SelectionMask::all_set(ids.len());
    prepared.eval_batch(ctx, &ids, &mut mask).unwrap();
    assert_eq!(
        store
            .filter_calls
            .load(std::sync::atomic::Ordering::Relaxed),
        1,
        "the whole program reached the store's filter once"
    );
    for (i, &expected) in expected.iter().enumerate() {
        assert_eq!(
            mask.is_set(i),
            expected,
            "node {} diverged after the store declined",
            ids[i]
        );
    }
}

/// One key's zone cell over every node of `ids`, from the cells the rows
/// actually hold: a null or a non-null slot may appear, and the bounds are
/// kept only for one integer kind — the store's `ColumnZone::from_stats`
/// rule, so a mixed-type or float key carries no proven bounds.
fn zone_cell_of(
    graph: &ExecGraph<'_>,
    ids: &[NodeId],
    key: &relate_names::NamedToken<relate_names::PropKeyId>,
) -> ZoneCell {
    let mut null = false;
    let mut values = Vec::new();
    for &id in ids {
        match graph.node_prop_resolved(id, key).unwrap() {
            Some(value) if !value.is_null() => values.push(value),
            _ => null = true,
        }
    }
    let (min, max) = if !values.is_empty() && values.iter().all(|v| matches!(v, Value::Int(_))) {
        let ints: Vec<i64> = values.iter().map(|value| value.as_int().unwrap()).collect();
        (
            Some(Value::Int(*ints.iter().min().unwrap())),
            Some(Value::Int(*ints.iter().max().unwrap())),
        )
    } else {
        (None, None)
    };
    ZoneCell {
        null,
        non_null: !values.is_empty(),
        min,
        max,
    }
}

/// The columnar row evaluator answers every row exactly as the scalar
/// `admits` walk does, and the zone evaluator never prunes a group a row of
/// which the row evaluator admits.
#[test]
fn columnar_evaluators_agree_with_the_row_evaluator() {
    let (g, ids) = make_test_graph();
    let v = var_tok("n");
    let mut params = BTreeMap::new();
    params.insert("thresh".into(), Value::Int(18));
    let gt = |key: &str, bound: Expr| Expr::Binary {
        op: BinaryOp::Gt,
        left: Box::new(var_prop("n", key)),
        right: Box::new(bound),
    };
    let preds: Vec<(&str, Expr)> = vec![
        ("comparison", gt("age", Expr::Int(20))),
        ("negative range", gt("score", Expr::Int(-100))),
        (
            "mirrored comparison",
            Expr::Binary {
                op: BinaryOp::Lt,
                left: Box::new(Expr::Int(20)),
                right: Box::new(var_prop("n", "age")),
            },
        ),
        (
            "string equality",
            Expr::Binary {
                op: BinaryOp::Eq,
                left: Box::new(var_prop("n", "tag")),
                right: Box::new(Expr::String("alpha".into())),
            },
        ),
        (
            "boolean equality",
            Expr::Binary {
                op: BinaryOp::Eq,
                left: Box::new(var_prop("n", "active")),
                right: Box::new(Expr::Bool(true)),
            },
        ),
        (
            "two-property comparison",
            Expr::Binary {
                op: BinaryOp::Gt,
                left: Box::new(var_prop("n", "score")),
                right: Box::new(var_prop("n", "min_score")),
            },
        ),
        (
            "OR",
            Expr::Binary {
                op: BinaryOp::Or,
                left: Box::new(gt("age", Expr::Int(20))),
                right: Box::new(gt("score", Expr::Int(15))),
            },
        ),
        (
            "NOT",
            Expr::Unary {
                op: UnaryOp::Not,
                expr: Box::new(Expr::Binary {
                    op: BinaryOp::Lte,
                    left: Box::new(var_prop("n", "age")),
                    right: Box::new(Expr::Int(20)),
                }),
            },
        ),
        (
            "parameter comparison",
            gt("age", Expr::Parameter("thresh".into())),
        ),
        (
            "IN list",
            Expr::Binary {
                op: BinaryOp::In,
                left: Box::new(var_prop("n", "score")),
                right: Box::new(Expr::List(vec![
                    Expr::Int(10),
                    Expr::Int(20),
                    Expr::Int(30),
                ])),
            },
        ),
        (
            "IS NULL",
            Expr::Unary {
                op: UnaryOp::IsNull,
                expr: Box::new(var_prop("n", "tag")),
            },
        ),
        (
            "IS NOT NULL",
            Expr::Unary {
                op: UnaryOp::IsNotNull,
                expr: Box::new(var_prop("n", "age")),
            },
        ),
    ];

    let graph = ExecGraph::read(&g);
    for (name, pred) in preds {
        let code = NodeBytecode::compile_entries_and_exprs_in_scope(
            Some(&v),
            std::iter::empty(),
            std::slice::from_ref(&pred),
            ValueScope::none(),
        )
        .unwrap_or_else(|| panic!("{name}: the predicate must compile"));
        let ctx = ExecCtx::new(&graph, &params);
        let mut prepared = code.prepare(ctx).unwrap();
        let expected: Vec<bool> = ids
            .iter()
            .map(|&id| prepared.admits(ctx, id).unwrap())
            .collect();
        // A batch pass resolves every row-invariant bound into the stage state.
        let mut mask = SelectionMask::all_set(ids.len());
        prepared.eval_batch(ctx, &ids, &mut mask).unwrap();
        let consts: Vec<Value> = prepared
            .consts
            .iter()
            .map(|value| value.clone().expect("the batch pass resolved every bound"))
            .collect();

        let mut stack = Vec::new();
        for (i, &id) in ids.iter().enumerate() {
            let holds = code
                .holds_cells(&consts, &mut stack, |slot| {
                    graph
                        .node_prop_resolved(id, &code.key_slots()[slot as usize])
                        .unwrap()
                        .unwrap_or(Value::Null)
                })
                .unwrap();
            assert_eq!(
                holds,
                Some(expected[i]),
                "{name}: the columnar row evaluator diverged on node {id}"
            );
        }

        let zones: Vec<ZoneCell> = (0..code.key_slots().len())
            .map(|slot| zone_cell_of(&graph, &ids, &code.key_slots()[slot]))
            .collect();
        let answer = code
            .zone_verdict(&consts, |slot| Ok(zones[slot as usize].clone()))
            .unwrap();
        let any_holds = expected.iter().any(|&holds| holds);
        let all_hold = expected.iter().all(|&holds| holds);
        if any_holds {
            assert_ne!(
                answer,
                Some(ZoneAnswer::NoRow),
                "{name}: the zone pruned a group holding a matching row"
            );
        }
        if answer == Some(ZoneAnswer::NoRow) {
            assert!(
                !any_holds,
                "{name}: the zone kept a group it proves cannot match"
            );
        }
        if answer == Some(ZoneAnswer::EveryRow) {
            assert!(
                all_hold,
                "{name}: the zone skipped a group that holds a failing row"
            );
        }
    }
}

/// The zone domain prunes from the bounds and the null presence alone, and
/// declines an operation outside the columnar vocabulary.
#[test]
fn the_zone_domain_prunes_only_what_cannot_match() {
    let bounded = ZoneCell {
        null: false,
        non_null: true,
        min: Some(Value::Int(-10)),
        max: Some(Value::Int(20)),
    };
    let code = |op: BinaryOp, bound: Expr, consts: Vec<Value>| {
        let code = NodeBytecode::from_cmp(named_tok("score"), op, &bound).unwrap();
        code.zone_verdict(&consts, |_| Ok(bounded.clone())).unwrap()
    };
    // The bounds exclude every value the comparison could hold for.
    assert_eq!(
        code(BinaryOp::Lt, Expr::Int(-100), vec![Value::Int(-100)]),
        Some(ZoneAnswer::NoRow),
        "no score is below -100"
    );
    assert_eq!(
        code(BinaryOp::Gt, Expr::Int(20), vec![Value::Int(20)]),
        Some(ZoneAnswer::NoRow),
        "no score is above 20"
    );
    // The bounds admit a matching value.
    assert_eq!(
        code(BinaryOp::Lt, Expr::Int(0), vec![Value::Int(0)]),
        Some(ZoneAnswer::Mixed),
        "scores below 0 exist"
    );
    assert_eq!(
        code(BinaryOp::Gte, Expr::Int(20), vec![Value::Int(20)]),
        Some(ZoneAnswer::Mixed),
        "the maximum is 20"
    );

    // An all-null group: a comparison is null for every row, IS NULL holds.
    let all_null = ZoneCell {
        null: true,
        non_null: false,
        min: None,
        max: None,
    };
    let gt = NodeBytecode::from_cmp(named_tok("score"), BinaryOp::Gt, &Expr::Int(0)).unwrap();
    assert_eq!(
        gt.zone_verdict(&[Value::Int(0)], |_| Ok(all_null.clone()))
            .unwrap(),
        Some(ZoneAnswer::NoRow)
    );
    let is_null = NodeBytecode::from_null(named_tok("score"), true).unwrap();
    assert_eq!(
        is_null.zone_verdict(&[], |_| Ok(all_null.clone())).unwrap(),
        Some(ZoneAnswer::EveryRow)
    );

    // A `=~` predicate is outside the columnar vocabulary: both domains
    // decline rather than answer.
    let regex = NodeBytecode::compile_entries_and_exprs_in_scope(
        Some(&var_tok("n")),
        std::iter::empty(),
        std::slice::from_ref(&Expr::Binary {
            op: BinaryOp::Regex,
            left: Box::new(var_prop("n", "tag")),
            right: Box::new(Expr::String("a.*".into())),
        }),
        ValueScope::none(),
    )
    .unwrap();
    assert_eq!(
        regex
            .zone_verdict(&[Value::String("a.*".into())], |_| Ok(bounded.clone()))
            .unwrap(),
        None
    );
    assert_eq!(
        regex
            .holds_cells(&[Value::String("a.*".into())], &mut Vec::new(), |_| {
                Value::String("alpha".into())
            })
            .unwrap(),
        None
    );
}
