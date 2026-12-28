//! ADR-1065 plan shape: the store tier changes how a read answers, never the
//! plan. A scan projection, an `ORDER BY` and a `DISTINCT` land on the same
//! operator tree store-on and store-off, across a single comparison, a
//! range, an `IN` list, `IS [NOT] NULL`, `OR`, `NOT`, an inline pattern
//! predicate (`{i: 5}`) vs a clause `WHERE`, a `$param` vs a literal
//! predicate, a reversed comparison operand, a two-property predicate and a
//! reversed relationship direction — the pushed filter answers each over the
//! store's typed columns without moving the plan off the same operator the
//! store-off open (and the row evaluator it falls back to) uses. The physical path's own operator tree is pinned by
//! `relate-executor`'s `physical::tests` — `PROFILE` always runs the
//! interpreter (ADR-0914 §4), so the store-tier invariant is what this file
//! asserts for the statements the physical `Project` serves. A child module of
//! the parity binary, which must stay its own test binary for the preview-Once
//! rule.

use std::collections::BTreeMap;
use std::sync::Arc;

use relate::{Connection, OpenOptions, PlanNode, Value};

use super::exclusive;
use super::{seeded_store, store_on};

/// One plan tree's operators in pre-order — the shape a store tier must never
/// change.
fn operators(node: &PlanNode, out: &mut Vec<String>) {
    out.push(node.operator.clone());
    for child in &node.children {
        operators(child, out);
    }
}

pub(super) fn plan_operators(
    conn: &mut Connection,
    statement: &str,
    params: &BTreeMap<String, Value>,
) -> Vec<String> {
    let result = conn
        .query_with_params(&format!("PROFILE {statement}"), params.clone())
        .unwrap_or_else(|error| panic!("PROFILE failed: {statement}: {error}"));
    let root = result.plan_root().expect("PROFILE stamps a plan tree");
    let mut out = Vec::new();
    operators(root, &mut out);
    out
}

#[test]
fn store_on_plans_match_store_off_across_projection_order_and_distinct() {
    let _exclusive = exclusive();
    // One node per id with a self-loop `:R`, so the projection, the two orders
    // and the forward/reverse expands all run over the same shape.
    const SEED: &str = "UNWIND range(0, 39) AS i CREATE (n:P {i: i})-[:R]->(n)";
    let (_off_dir, off_db) = seeded_store(OpenOptions::default(), SEED);
    let (_on_dir, on_db) = seeded_store(store_on(), SEED);
    assert!(
        on_db.vortex_parts() >= 1,
        "the store-on side restores the parquet-wide parts"
    );
    let mut off = off_db.connect().unwrap();
    let mut on = on_db.connect().unwrap();

    let literal = BTreeMap::new();
    let param = BTreeMap::from([("lim".to_string(), Value::Int(5))]);
    let ids = BTreeMap::from([(
        "ids".to_string(),
        Value::List(Arc::new(vec![Value::Int(3), Value::Int(7), Value::Int(9)])),
    )]);

    // One equality in its three spellings: the inline pattern predicate and the
    // clause `WHERE`, with a literal and with a `$param` value.
    const INLINE: &str = "MATCH (n:P {i: 5}) RETURN n.i AS v";
    const CLAUSE: &str = "MATCH (n:P WHERE n.i = 5) RETURN n.i AS v";
    const CLAUSE_PARAM: &str = "MATCH (n:P WHERE n.i = $lim) RETURN n.i AS v";

    let cases: [(&str, &BTreeMap<String, Value>); 38] = [
        ("MATCH (n:P) RETURN n.i AS v", &literal),
        ("MATCH (n:P) WHERE n.i > 5 RETURN n.i AS v", &literal),
        ("MATCH (n:P) WHERE n.i > 5 WITH n RETURN n.i AS v", &literal),
        ("MATCH (n:P) WHERE n.i > $lim RETURN n.i AS v", &param),
        (
            "MATCH (n:P) WHERE n.i >= 5 AND n.i <= 20 RETURN n.i AS v",
            &literal,
        ),
        ("MATCH (n:P) WHERE n.i <> 5 RETURN n.i AS v", &literal),
        (
            "MATCH (n:P) WHERE n.i = 5 OR n.i = 7 RETURN n.i AS v",
            &literal,
        ),
        ("MATCH (n:P) WHERE NOT n.i = 5 RETURN n.i AS v", &literal),
        (
            "MATCH (n:P) WHERE n.i IN [5, 7, 9] RETURN n.i AS v",
            &literal,
        ),
        ("MATCH (n:P) WHERE n.s IS NULL RETURN n.s AS v", &literal),
        (
            "MATCH (n:P) WHERE n.s IS NOT NULL RETURN n.s AS v",
            &literal,
        ),
        // The reversed comparison operand answers the same operator tree as
        // the forward spelling.
        ("MATCH (n:P) WHERE 5 < n.i RETURN n.i AS v", &literal),
        // A two-property predicate's two conjuncts compile into the one
        // `Filter` over the scan.
        (
            "MATCH (n:P) WHERE n.i > 5 AND n.s <> 'n5' RETURN n.i AS v",
            &literal,
        ),
        ("MATCH (n:P) RETURN n.i ORDER BY n.i LIMIT 5", &literal),
        ("MATCH (n:P) RETURN n.i ORDER BY n.i DESC LIMIT 5", &literal),
        ("MATCH (n:P) RETURN DISTINCT n.i", &literal),
        ("MATCH (n:P)-[:R]->(m) RETURN m.i AS v", &literal),
        ("MATCH (n:P)<-[:R]-(m) RETURN m.i AS v", &literal),
        (INLINE, &literal),
        (CLAUSE, &literal),
        (CLAUSE_PARAM, &param),
        // A property no node interning ever carried: the store declines the
        // key and the row evaluator answers, on the same operator tree.
        ("MATCH (n:P) WHERE n.missing = 1 RETURN n.i AS v", &literal),
        // The `id(n)` batch shapes the A/B harness's `batch_in_*`/`batch_range`
        // probes measure: an `id` predicate on a projection and a zero-hop
        // aggregate (literal and `$param` list, and a range), labelled and
        // unlabelled — each lands on the same operator tree store-on and
        // store-off.
        (
            "MATCH (n:P) WHERE id(n) IN [3, 7, 9] RETURN n.i AS v",
            &literal,
        ),
        (
            "MATCH (n:P) WHERE id(n) IN [3, 7, 9] RETURN count(n.i) AS v",
            &literal,
        ),
        (
            "MATCH (n:P) WHERE id(n) IN $ids RETURN count(n.i) AS v",
            &ids,
        ),
        (
            "MATCH (n:P) WHERE id(n) >= 5 AND id(n) < 20 RETURN count(n.i) AS v",
            &literal,
        ),
        (
            "MATCH (n) WHERE id(n) IN [3, 7, 9] RETURN count(n.i) AS v",
            &literal,
        ),
        // The same batch family in its other spellings: the clause `WHERE`
        // form, a `$param` list in the clause form, a reversed id list, the
        // `=  OR =` mirror of an `IN` list, and the range with its operands
        // mirrored — every one lands on the base shape's operator tree.
        (
            "MATCH (n:P WHERE id(n) IN [3, 7, 9]) RETURN count(n.i) AS v",
            &literal,
        ),
        (
            "MATCH (n:P WHERE id(n) IN $ids) RETURN count(n.i) AS v",
            &ids,
        ),
        (
            "MATCH (n:P) WHERE id(n) IN [9, 3, 7] RETURN count(n.i) AS v",
            &literal,
        ),
        (
            "MATCH (n:P) WHERE id(n) = 3 OR id(n) = 7 OR id(n) = 9 RETURN count(n.i) AS v",
            &literal,
        ),
        (
            "MATCH (n:P) WHERE 5 <= id(n) AND 20 > id(n) RETURN count(n.i) AS v",
            &literal,
        ),
        // An `id(n)` range beside an OR-served union: the union answers the
        // arms and the range bounds its ids, on the same operator tree the
        // store-off open uses. `$param` arms, a `NOT` over the union and an
        // `IN` list are the same shape.
        (
            "MATCH (n:P) WHERE id(n) >= 5 AND id(n) < 20 AND (n.i = 1 OR n.i = 2) \
             RETURN count(n.i) AS v",
            &literal,
        ),
        (
            "MATCH (n:P) WHERE id(n) >= 5 AND id(n) < 20 AND (n.i = $lim OR n.i = 7) \
             RETURN count(n.i) AS v",
            &param,
        ),
        (
            "MATCH (n:P) WHERE id(n) >= 5 AND id(n) < 20 AND NOT (n.i = 1 OR n.i = 2) \
             RETURN count(n.i) AS v",
            &literal,
        ),
        (
            "MATCH (n:P) WHERE id(n) >= 5 AND id(n) < 20 AND n.i IN [1, 2] \
             RETURN count(n.i) AS v",
            &literal,
        ),
        (
            "MATCH (n:P) WHERE id(n) >= 5 AND id(n) < 20 AND (n.i = 1 OR n.i = 2) \
             RETURN n.i AS v",
            &literal,
        ),
        (
            "MATCH (n) WHERE id(n) >= 5 AND id(n) < 20 AND (n.i = 1 OR n.i = 2) \
             RETURN count(n.i) AS v",
            &literal,
        ),
    ];

    for (statement, params) in cases {
        let off_ops = plan_operators(&mut off, statement, params);
        let on_ops = plan_operators(&mut on, statement, params);
        assert_eq!(
            on_ops, off_ops,
            "plan shape diverged store-on vs store-off: {statement}"
        );
    }

    // The inline pattern predicate and the clause `WHERE` say the same equality,
    // so they must lower to one operator tree — a `$param` value must not move
    // it either.
    let inline_ops = plan_operators(&mut off, INLINE, &literal);
    for (statement, params) in [(CLAUSE, &literal), (CLAUSE_PARAM, &param)] {
        assert_eq!(
            plan_operators(&mut off, statement, params),
            inline_ops,
            "the inline pattern predicate and the clause WHERE diverged: {statement}"
        );
    }

    // The `id(n)` batch family's spellings must land on ONE operator tree: the
    // clause `WHERE` form, a `$param` list, a reversed list and the `= OR =`
    // mirror of an `IN` list all answer the base `WHERE id(n) IN [...]` shape's
    // plan.
    const BATCH_IN: &str = "MATCH (n:P) WHERE id(n) IN [3, 7, 9] RETURN count(n.i) AS v";
    let batch_ops = plan_operators(&mut off, BATCH_IN, &literal);
    for (statement, params) in [
        (
            "MATCH (n:P WHERE id(n) IN [3, 7, 9]) RETURN count(n.i) AS v",
            &literal,
        ),
        (
            "MATCH (n:P WHERE id(n) IN $ids) RETURN count(n.i) AS v",
            &ids,
        ),
        (
            "MATCH (n:P) WHERE id(n) IN [9, 3, 7] RETURN count(n.i) AS v",
            &literal,
        ),
        (
            "MATCH (n:P) WHERE id(n) = 3 OR id(n) = 7 OR id(n) = 9 RETURN count(n.i) AS v",
            &literal,
        ),
    ] {
        assert_eq!(
            plan_operators(&mut off, statement, params),
            batch_ops,
            "the id(n) batch family's spellings diverged: {statement}"
        );
    }
}
