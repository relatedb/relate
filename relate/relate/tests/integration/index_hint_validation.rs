//! Index-hint fulfillability end to end: the hints Neo4j refuses at compile
//! time — a `USING TEXT INDEX` hint compared against a value known not to be
//! a string, a hint whose property occurs only under `XOR`, and a hint whose
//! label no disjunction arm carries — fail with the unfulfillable-hint
//! error, while the hinted queries Neo4j serves keep their answers and
//! their plans — a hint on one arm of a pattern label disjunction among
//! them (live Neo4j 2026.11).

use crate::common;

use common::fixtures::connection;
use common::plan::{find_node, find_nodes_where, plan};
use common::rows::{assert_ce_rejection, run, run_with_params, scalar_one};
use common::values::{int, params, string};

fn hinted_store() -> relate::Connection {
    let mut conn = connection();
    for statement in [
        "CREATE (:Person {name: 'Alice', age: 30}), (:Person {name: 'Bob', age: 40}), \
         (:Movie {title: 'Heat'}), (:Movie {title: 'Alien'}), (:Genre {title: 'Heat'}), \
         (:PtC {id: 1, v: point({x: 1.0, y: 2.0})}), (:PtC {id: 4, v: point({x: 1.0, y: 2.0})}), \
         (:Comp {id: 1, a: 1, b: 'a'}), (:Comp {id: 2, a: 1, b: 'b'}), \
         (:Comp {id: 3, a: 1, b: 'c'})",
        "CREATE RANGE INDEX FOR (n:Person) ON (n.age)",
        "CREATE TEXT INDEX FOR (n:Person) ON (n.name)",
        "CREATE TEXT INDEX FOR (n:Movie) ON (n.title)",
        "CREATE RANGE INDEX FOR (n:Movie) ON (n.title)",
        "CREATE POINT INDEX p_PtC FOR (n:PtC) ON (n.v)",
        "CREATE RANGE INDEX comp_ab FOR (n:Comp) ON (n.a, n.b)",
    ] {
        run(&mut conn, statement);
    }
    conn
}

/// A TEXT hint compared against a non-string, a TEXT hint over an `IN` list
/// holding a non-string, a plain hint whose property occurs only under
/// `XOR`, and a plain hint whose label no pattern disjunction arm carries
/// (a foreign label, a case-mismatched one, or one under a negation) are
/// each refused, naming the hint as written. Each statement runs twice —
/// the second run takes the plan cache's template path — and the integer
/// statement is followed by another integer sharing its template.
#[test]
fn unservable_hints_are_refused() {
    let mut conn = hinted_store();
    for (statement, hint) in [
        (
            "MATCH (n:Person) USING TEXT INDEX n:Person(age) WHERE n.age = 30 \
             RETURN count(*) AS c",
            "USING TEXT INDEX n:Person(age)",
        ),
        (
            "MATCH (n:Person) USING TEXT INDEX n:Person(age) WHERE n.age = 40 \
             RETURN count(*) AS c",
            "USING TEXT INDEX n:Person(age)",
        ),
        (
            "MATCH (n:Person) USING TEXT INDEX n:Person(name) \
             WHERE n.name IN ['Alice', null] RETURN count(*) AS c",
            "USING TEXT INDEX n:Person(name)",
        ),
        (
            "MATCH (n:Movie) USING INDEX n:Movie(title) \
             WHERE (false XOR n.title = 'Heat') RETURN count(*) AS c",
            "USING INDEX n:Movie(title)",
        ),
        (
            "MATCH (n:Person|Genre) USING INDEX n:Movie(title) WHERE n.title = 'Heat' \
             RETURN count(*) AS c",
            "USING INDEX n:Movie(title)",
        ),
        (
            "MATCH (n:movie|Genre) USING INDEX n:Movie(title) WHERE n.title = 'Heat' \
             RETURN count(*) AS c",
            "USING INDEX n:Movie(title)",
        ),
        (
            "MATCH (n:!Movie|Genre) USING INDEX n:Movie(title) WHERE n.title = 'Heat' \
             RETURN count(*) AS c",
            "USING INDEX n:Movie(title)",
        ),
        (
            "MATCH (n:PtC) USING POINT INDEX n:PtC(v) WHERE n.v IS NOT NULL \
             RETURN count(*) AS c",
            "USING POINT INDEX n:PtC(v)",
        ),
        (
            "MATCH (n:PtC) USING POINT INDEX n:PtC(v) \
             WHERE point.distance(n.v, point({x: 1.0, y: 2.0})) > 1.0 \
             RETURN count(*) AS c",
            "USING POINT INDEX n:PtC(v)",
        ),
    ] {
        for _ in 0..2 {
            assert_ce_rejection(
                &mut conn,
                statement,
                &format!("the hint(s) {hint} cannot be fulfilled"),
                "SyntaxError",
            );
        }
    }
}

/// The servable neighbours keep their answers: a TEXT hint against a string
/// (literal or parameter), a plain hint reached through `OR` or `NOT`, a
/// plain hint served by `IS NOT NULL` alone, and a hint on one arm of a
/// pattern label disjunction (the plain, RANGE and TEXT spellings, and the
/// `IS NOT NULL` composition) — each answers what its unhinted twin does.
#[test]
fn servable_hints_keep_their_answers() {
    let mut conn = hinted_store();
    for (statement, expected) in [
        (
            "MATCH (n:Person) USING TEXT INDEX n:Person(name) WHERE n.name = 'Alice' \
             RETURN count(*) AS c",
            1,
        ),
        (
            "MATCH (n:Person) USING TEXT INDEX n:Person(age) WHERE n.age = '30' \
             RETURN count(*) AS c",
            0,
        ),
        (
            "MATCH (n:Person) USING TEXT INDEX n:Person(name) \
             WHERE n.name IN ['Alice', 'Bob'] RETURN count(*) AS c",
            2,
        ),
        (
            "MATCH (n:Movie) USING INDEX n:Movie(title) \
             WHERE n.title = 'Heat' OR n.title = 'Alien' RETURN count(*) AS c",
            2,
        ),
        (
            "MATCH (n:Movie) USING INDEX n:Movie(title) WHERE NOT (n.title = 'Heat') \
             RETURN count(*) AS c",
            1,
        ),
        (
            "MATCH (n:Person) USING INDEX n:Person(age) WHERE n.age IS NOT NULL \
             RETURN count(*) AS c",
            2,
        ),
        (
            "MATCH (n:Movie|Genre) USING INDEX n:Movie(title) WHERE n.title = 'Heat' \
             RETURN count(*) AS c",
            2,
        ),
        (
            "MATCH (n:Movie|Genre) USING RANGE INDEX n:Movie(title) \
             WHERE n.title = 'Heat' RETURN count(*) AS c",
            2,
        ),
        (
            "MATCH (n:Movie|Genre) USING TEXT INDEX n:Movie(title) \
             WHERE n.title CONTAINS 'e' RETURN count(*) AS c",
            3,
        ),
        (
            "MATCH (n:Movie|Genre) USING INDEX n:Movie(title) WHERE n.title IS NOT NULL \
             RETURN count(*) AS c",
            3,
        ),
        (
            "MATCH (n:PtC) USING POINT INDEX n:PtC(v) WHERE n.v = point({x: 1.0, y: 2.0}) \
             RETURN count(*) AS c",
            2,
        ),
        (
            "MATCH (n:PtC) USING POINT INDEX n:PtC(v) \
             WHERE point.withinBBox(n.v, point({x: 0.0, y: 0.0}), point({x: 2.0, y: 3.0})) \
             RETURN count(*) AS c",
            2,
        ),
        (
            "MATCH (n:PtC) USING POINT INDEX n:PtC(v) \
             WHERE point.distance(n.v, point({x: 1.0, y: 2.0})) <= 1.0 \
             RETURN count(*) AS c",
            2,
        ),
    ] {
        assert_eq!(
            scalar_one(&mut conn, statement),
            int(expected),
            "{statement}"
        );
    }
    let parameterized = run_with_params(
        &mut conn,
        "MATCH (n:Person) USING TEXT INDEX n:Person(name) WHERE n.name = $name \
         RETURN count(*) AS c",
        params(&[("name", string("Bob"))]),
    );
    assert_eq!(parameterized.rows, vec![vec![int(1)]]);
}

/// A composite hint needs a predicate on every hinted key: one key alone is
/// refused, while both keys — from WHERE, an inline map, or both — answer
/// what the unhinted query does (live Neo4j 2026.11).
#[test]
fn a_composite_hint_needs_every_key() {
    let mut conn = hinted_store();
    for (statement, hint) in [
        (
            "MATCH (n:Comp) USING INDEX n:Comp(a, b) WHERE n.a = 1 RETURN n.id AS id ORDER BY id",
            "USING INDEX n:Comp(a, b)",
        ),
        (
            "MATCH (n:Comp {a: 1}) USING RANGE INDEX n:Comp(a, b) RETURN n.id AS id",
            "USING RANGE INDEX n:Comp(a, b)",
        ),
    ] {
        assert_ce_rejection(
            &mut conn,
            statement,
            &format!("the hint(s) {hint} cannot be fulfilled"),
            "SyntaxError",
        );
    }
    for statement in [
        "MATCH (n:Comp) USING INDEX n:Comp(a, b) WHERE n.a = 1 AND n.b = 'b' \
         RETURN n.id AS id",
        "MATCH (n:Comp {a: 1}) USING INDEX n:Comp(a, b) WHERE n.b = 'b' RETURN n.id AS id",
        "MATCH (n:Comp {a: 1, b: 'b'}) USING INDEX n:Comp(a, b) RETURN n.id AS id",
        "MATCH (n:Comp {b: 'b'}) USING RANGE INDEX n:Comp(b, a) WHERE n.a = 1 \
         RETURN n.id AS id",
    ] {
        assert_eq!(scalar_one(&mut conn, statement), int(2), "{statement}");
    }
}

/// The operator names of a PROFILE plan, pre-order.
fn operator_names(profiled: &relate::QueryResult) -> Vec<String> {
    find_nodes_where(plan(profiled), |_| true)
        .into_iter()
        .map(|node| node.operator.clone())
        .collect()
}

/// The hint is validation only: a servable hinted query plans exactly the
/// operators its unhinted twin plans, across the syntactic perturbations
/// (hint spelling, mirrored comparison, parentheses, `$param` vs literal,
/// `OR`/`NOT` wrapping) — the range-index equality on the index seek, the
/// text-index shapes on the plan the unhinted query takes, and the
/// disjunction-arm hint on its twin's plan (plain and RANGE spellings).
#[test]
fn a_servable_hint_keeps_the_unhinted_plan() {
    let mut conn = hinted_store();
    let range_seek = "PROFILE MATCH (n:Person) WHERE n.age = 30 RETURN count(*) AS c";
    let disjunction_seek =
        "PROFILE MATCH (n:Movie|Genre) WHERE n.title = 'Heat' RETURN count(*) AS c";
    let profiled = run(&mut conn, range_seek);
    assert!(
        find_node(plan(&profiled), "NodeIndexSeek").is_some(),
        "the range equality seeks: {:?}",
        plan(&profiled)
    );
    for (unhinted, hinted) in [
        (
            range_seek,
            "PROFILE MATCH (n:Person) USING INDEX n:Person(age) WHERE n.age = 30 \
             RETURN count(*) AS c",
        ),
        (
            range_seek,
            "PROFILE MATCH (n:Person) USING RANGE INDEX n:Person(age) WHERE n.age = 30 \
             RETURN count(*) AS c",
        ),
        (
            range_seek,
            "PROFILE MATCH (n:Person) USING INDEX n:Person(age) WHERE 30 = n.age \
             RETURN count(*) AS c",
        ),
        (
            range_seek,
            "PROFILE MATCH (n:Person) USING INDEX n:Person(age) WHERE (n.age = 30) \
             RETURN count(*) AS c",
        ),
        (
            "PROFILE MATCH (n:Person) WHERE n.name = 'Alice' RETURN count(*) AS c",
            "PROFILE MATCH (n:Person) USING TEXT INDEX n:Person(name) WHERE n.name = 'Alice' \
             RETURN count(*) AS c",
        ),
        (
            "PROFILE MATCH (n:Person) WHERE 'Alice' = n.name RETURN count(*) AS c",
            "PROFILE MATCH (n:Person) USING TEXT INDEX n:Person(name) WHERE 'Alice' = n.name \
             RETURN count(*) AS c",
        ),
        (
            "PROFILE MATCH (n:Person) WHERE n.name CONTAINS 'li' RETURN count(*) AS c",
            "PROFILE MATCH (n:Person) USING TEXT INDEX n:Person(name) WHERE n.name CONTAINS 'li' \
             RETURN count(*) AS c",
        ),
        (
            "PROFILE MATCH (n:Movie) WHERE n.title = 'Heat' OR n.title = 'Alien' \
             RETURN count(*) AS c",
            "PROFILE MATCH (n:Movie) USING INDEX n:Movie(title) \
             WHERE n.title = 'Heat' OR n.title = 'Alien' RETURN count(*) AS c",
        ),
        (
            "PROFILE MATCH (n:Movie) WHERE NOT (n.title = 'Heat') RETURN count(*) AS c",
            "PROFILE MATCH (n:Movie) USING INDEX n:Movie(title) WHERE NOT (n.title = 'Heat') \
             RETURN count(*) AS c",
        ),
        (
            disjunction_seek,
            "PROFILE MATCH (n:Movie|Genre) USING INDEX n:Movie(title) \
             WHERE n.title = 'Heat' RETURN count(*) AS c",
        ),
        (
            disjunction_seek,
            "PROFILE MATCH (n:Movie|Genre) USING RANGE INDEX n:Movie(title) \
             WHERE n.title = 'Heat' RETURN count(*) AS c",
        ),
        (
            "PROFILE MATCH (n:PtC) WHERE n.v = point({x: 1.0, y: 2.0}) RETURN count(*) AS c",
            "PROFILE MATCH (n:PtC) USING POINT INDEX n:PtC(v) \
             WHERE n.v = point({x: 1.0, y: 2.0}) RETURN count(*) AS c",
        ),
        (
            "PROFILE MATCH (n:PtC) \
             WHERE point.withinBBox(n.v, point({x: 0.0, y: 0.0}), point({x: 2.0, y: 3.0})) \
             RETURN count(*) AS c",
            "PROFILE MATCH (n:PtC) USING POINT INDEX n:PtC(v) \
             WHERE point.withinBBox(n.v, point({x: 0.0, y: 0.0}), point({x: 2.0, y: 3.0})) \
             RETURN count(*) AS c",
        ),
        (
            "PROFILE MATCH (n:PtC) \
             WHERE point.distance(n.v, point({x: 1.0, y: 2.0})) < 1.0 \
             RETURN count(*) AS c",
            "PROFILE MATCH (n:PtC) USING POINT INDEX n:PtC(v) \
             WHERE point.distance(n.v, point({x: 1.0, y: 2.0})) < 1.0 \
             RETURN count(*) AS c",
        ),
    ] {
        assert_eq!(
            operator_names(&run(&mut conn, hinted)),
            operator_names(&run(&mut conn, unhinted)),
            "{hinted}"
        );
    }
    let age = || params(&[("age", int(30))]);
    let unhinted = run_with_params(
        &mut conn,
        "PROFILE MATCH (n:Person) WHERE n.age = $age RETURN count(*) AS c",
        age(),
    );
    let hinted = run_with_params(
        &mut conn,
        "PROFILE MATCH (n:Person) USING INDEX n:Person(age) WHERE n.age = $age \
         RETURN count(*) AS c",
        age(),
    );
    assert_eq!(operator_names(&hinted), operator_names(&unhinted));
    assert_eq!(operator_names(&hinted), operator_names(&profiled));
}
