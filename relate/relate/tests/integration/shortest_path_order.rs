//! REL8-3646: comma-separated endpoint patterns in the same `MATCH` /
//! `OPTIONAL MATCH` must bind both endpoints before `shortestPath()`,
//! `allShortestPaths()`, or keyword selective path selectors run so an
//! unbound far endpoint cannot widen into a fan that hits `(a, a)` and raises
//! a spurious 51N23 (`ShortestPathCommonEndNodes`).

use crate::common;

use common::fixtures::connection;
use common::rows::scalar;
use relate::Value;

fn assert_planned_patterns(
    res: &relate::QueryResult,
    operator: &str,
    planned_patterns: &str,
    context: &str,
) {
    let expand = common::plan::find_node(common::plan::plan(res), operator)
        .unwrap_or_else(|| panic!("{context}: expected {operator} operator"));
    assert!(
        common::plan::strategy_of(expand).is_some(),
        "{context}: expected `{}` strategy marker in {}",
        common::plan::STRATEGY_PREFIX,
        expand.details
    );
    assert!(
        expand.details.starts_with(planned_patterns),
        "{context}: expected planned patterns `{planned_patterns}` at start of {operator} details, got `{}`",
        expand.details
    );
}

fn seeded_shortest_path_order() -> relate::Connection {
    let mut c = connection();
    common::rows::run(
        &mut c,
        relate_test_support::shortest_path_order::SHORTEST_PATH_ORDER_SEED,
    );
    c
}

#[test]
fn comma_separated_shortest_path_perturbations_bind_endpoints_before_search() {
    let mut c = seeded_shortest_path_order();
    for case in relate_test_support::shortest_path_order::SHORTEST_PATH_ORDER_PERTURBATIONS {
        let res = common::rows::run(&mut c, &format!("PROFILE {}", case.cypher));
        assert_eq!(res.rows.len(), 1, "{}", case.cypher);
        let Value::Path(path) = &res.rows[0][0] else {
            panic!("{}: expected Path, got {:?}", case.cypher, res.rows[0][0]);
        };
        assert_eq!(path.rels.len(), 1, "{}", case.cypher);
        assert_planned_patterns(&res, case.operator, case.planned_patterns, case.cypher);
    }
}

#[test]
fn parameterized_comma_separated_shortest_path_binds_endpoints_before_search() {
    let mut c = seeded_shortest_path_order();
    let res = common::rows::run_with_params(
        &mut c,
        "PROFILE MATCH (a:Person {id: $a}), (b:Person {id: $b}), p = shortestPath((a)-[:KNOWS*]-(b)) RETURN p",
        common::values::params(&[("a", Value::Int(1)), ("b", Value::Int(2))]),
    );
    assert_eq!(res.rows.len(), 1);
    assert_planned_patterns(
        &res,
        "Expand",
        relate_test_support::shortest_path_order::CANONICAL_PAIR_PATTERNS,
        "parameterized shortestPath",
    );
}

#[test]
fn disconnected_distinct_endpoints_return_no_rows() {
    let mut c = seeded_shortest_path_order();
    let res = common::rows::run(
        &mut c,
        "MATCH (a:Person {id: 1}), (b:Person {id: 4}), p = shortestPath((a)-[:KNOWS*]-(b)) RETURN p",
    );
    assert!(res.rows.is_empty());
}

#[test]
fn genuine_common_end_nodes_still_raise_51n23() {
    let mut c = seeded_shortest_path_order();
    for same_end in [
        "MATCH (a:Person {id: 1}), (b:Person {id: 1}), p = shortestPath((a)-[:KNOWS*]-(b)) RETURN p",
        "MATCH (a:Person), (b:Person), p = shortestPath((a)-[:KNOWS*]-(b)) RETURN p",
        "MATCH (a:Person {id: 1}), p = shortestPath((a)-[:KNOWS*]-(a)) RETURN p",
    ] {
        common::rows::assert_ce_rejection(
            &mut c,
            same_end,
            common::ce_errors::SHORTEST_PATH_COMMON_END_NODES_SUFFIX,
            "SemanticError",
        );
    }
}

#[test]
fn distinct_filter_stays_exempt_from_51n23() {
    let mut c = seeded_shortest_path_order();
    assert_eq!(
        scalar(
            &mut c,
            "MATCH (a:Person), (b:Person), p = shortestPath((a)-[:KNOWS*]-(b)) WHERE a <> b RETURN count(p)"
        ),
        Value::Int(6)
    );
}

#[test]
fn zero_min_hops_stays_exempt_from_51n23() {
    let mut c = seeded_shortest_path_order();
    assert_eq!(
        scalar(
            &mut c,
            "MATCH (a:Person {id: 1}), (b:Person {id: 1}), p = shortestPath((a)-[:KNOWS*0..]-(b)) RETURN length(p)"
        ),
        Value::Int(0)
    );
}

#[test]
fn where_inequality_sibling_runs_before_shortest_path() {
    let mut c = seeded_shortest_path_order();
    // `p1.id = 1`, `t.id = 2`, so `b.id > t.id` is false for `b = p1` and true
    // for `b = p3`. Ordering `(t:Target)` before `p` lets `PairFilter` drop
    // `(p1, p1)` without raising 51N23 and returns the 2-hop path `p1 -> p3`.
    let sp = common::rows::run(
        &mut c,
        "PROFILE MATCH (a:Person {id: 1}), p = shortestPath((a)-[:KNOWS*]-(b:Person)), (t:Target) \
         WHERE b.id > t.id RETURN length(p)",
    );
    assert_eq!(sp.rows, vec![vec![Value::Int(2)]]);
    assert_planned_patterns(
        &sp,
        "Expand",
        "(t:Target), (a:Person), p = (a)-[:KNOWS*1..]-(b:Person)",
        "shortestPath with WHERE inequality sibling",
    );
}

#[test]
fn where_only_unselective_sibling_runs_after_keyword_selector() {
    let mut c = seeded_shortest_path_order();
    // Seed 20 `:Big` nodes ahead of the query so `(c:Big)` is an unselective
    // scan relative to the 4 `:Person` nodes. Keyword selective selectors allow
    // common end nodes and post-filter clause `WHERE`, so `(c:Big)` stays after
    // the connected `ANY SHORTEST` search instead of multiplying it.
    common::rows::run(&mut c, "UNWIND range(1, 20) AS i CREATE (:Big {score: i})");
    let kw = common::rows::run(
        &mut c,
        "PROFILE MATCH REPEATABLE ELEMENTS (a:Person {id: 1}), \
                 p = ANY SHORTEST (a)-[:KNOWS*1..5]-(b:Person), \
                 (c:Big) \
         WHERE b.id > c.score RETURN count(p)",
    );
    // `p1` reaches `p2` (`id: 2`, beats `score: 1`) and `p3` (`id: 3`, beats
    // `score: 1, 2`), so 1 + 2 = 3 matching `(p, c)` rows.
    assert_eq!(kw.rows, vec![vec![Value::Int(3)]]);
    assert_planned_patterns(
        &kw,
        "Expand",
        "(a:Person), p = (a)-[:KNOWS*1..5]-(b:Person), (c:Big)",
        "keyword selector with WHERE-only unselective sibling",
    );
}
