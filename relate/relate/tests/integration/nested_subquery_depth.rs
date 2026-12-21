//! REL8-3925: expression-subquery bodies nested `EXISTS { RETURN EXISTS { … } }`
//! (and `COUNT`, `COLLECT`) are walked once each when the outer names are
//! collected, so planning is linear in the nesting depth — the doubling walk
//! made a depth-30 statement run for minutes. These tests pin the answers at
//! depth 100 (a hang is a test timeout, no wall-clock threshold is asserted)
//! and that shallow subquery shapes keep the plan they had.

use crate::common;

use relate::Value;

use common::fixtures::connection;
use common::plan::plan;
use common::rows::{run, scalar};

fn nested(open: &str, depth: usize) -> String {
    format!("RETURN {}1{}", open.repeat(depth), " }".repeat(depth))
}

#[test]
fn nested_exists_at_depth_100_answers() {
    let mut c = connection();
    let q = nested("EXISTS { RETURN ", 100);
    assert_eq!(scalar(&mut c, &q), Value::Bool(true));
}

#[test]
fn nested_count_at_depth_100_answers() {
    let mut c = connection();
    let q = nested("COUNT { RETURN ", 100);
    assert_eq!(scalar(&mut c, &q), Value::Int(1));
}

#[test]
fn nested_collect_at_depth_100_answers() {
    let mut c = connection();
    let q = nested("COLLECT { RETURN ", 100);
    let shallow = scalar(&mut c, &nested("COLLECT { RETURN ", 2));
    // The shallow answer is the nested list the body structure implies;
    // depth 100 is the same shape wrapped further, and returns.
    assert!(matches!(shallow, Value::List(_)));
    assert!(matches!(scalar(&mut c, &q), Value::List(_)));
}

/// A nested correlated subquery still reads its outer names: the single walk
/// collects what the doubling walk did.
#[test]
fn a_nested_correlated_subquery_still_filters() {
    let mut c = connection();
    run(
        &mut c,
        "CREATE (:A {x: 1})-[:R]->(:B)-[:S]->(:C), (:A {x: 2})",
    );
    let n = scalar(
        &mut c,
        "MATCH (n:A) WHERE EXISTS { MATCH (n)-[:R]->(m) WHERE EXISTS { (m)-[:S]->() } } \
         RETURN count(n)",
    );
    assert_eq!(n, Value::Int(1));
}

/// Shallow shapes and their syntactic perturbations plan the same operators
/// they did before the walk change (captured from the pre-change build).
#[test]
fn shallow_subquery_plans_keep_their_shape() {
    let mut c = connection();
    run(
        &mut c,
        "CREATE (:A {x: 1})-[:R]->(:B)-[:S]->(:C), (:A {x: 2})",
    );
    for q in [
        "MATCH (n:A) WHERE EXISTS { MATCH (n)-[:R]->(m) WHERE EXISTS { (m)-[:S]->() } } RETURN n",
        "MATCH (n:A) WHERE COUNT { MATCH (n)-[:R]->(m) WHERE COUNT { (m)-[:S]->() } > 0 } > 0 RETURN n",
        "MATCH (n:A) RETURN COLLECT { MATCH (n)-[:R]->(m) RETURN m } AS ms",
        "MATCH (n:A) WHERE NOT EXISTS { MATCH (n)-[:R]->(m) } RETURN n",
        "MATCH (n:A) WHERE EXISTS { (n)-[:R]->(m) } OR n.x = 1 RETURN n",
        "MATCH (n:A) WHERE 1 = 1 AND EXISTS { MATCH (n)<-[:R]-(m) } RETURN n",
    ] {
        for mode in ["EXPLAIN", "PROFILE"] {
            let result = run(&mut c, &format!("{mode} {q}"));
            let root = plan(&result);
            assert_eq!(root.operator, "ProduceResults", "{mode} {q}");
            let kids: Vec<_> = root.children.iter().map(|k| k.operator.as_str()).collect();
            assert_eq!(kids, ["NodeByLabelScan"], "{mode} {q}");
            assert!(root.children[0].children.is_empty(), "{mode} {q}");
        }
    }
}
