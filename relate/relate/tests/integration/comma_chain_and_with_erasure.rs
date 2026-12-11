//! REL8-2351: pass-through `WITH` erasure between `MATCH` clauses with
//! disjoint explicit relationship types + comma-pattern-to-chain merge.

use std::collections::BTreeMap;

use crate::common;

use common::fixtures::connection;
use common::plan::{find_node_where, plan};
use relate::Value;

fn seed_social_network_mini(conn: &mut relate::Connection) {
    conn.query("CREATE (:State {state: 'NY', country: 'US'})")
        .unwrap();
    conn.query("CREATE (:State {state: 'CA', country: 'US'})")
        .unwrap();
    conn.query("CREATE (:City {city: 'NYC', country: 'US'})")
        .unwrap();
    conn.query("CREATE (:City {city: 'SF', country: 'US'})")
        .unwrap();
    conn.query("MATCH (c:City {city: 'NYC'}), (s:State {state: 'NY'}) CREATE (c)-[:CITY_IN]->(s)")
        .unwrap();
    conn.query("MATCH (c:City {city: 'SF'}), (s:State {state: 'CA'}) CREATE (c)-[:CITY_IN]->(s)")
        .unwrap();
    conn.query("CREATE (:Interest {interest: 'Rust'})").unwrap();
    conn.query("CREATE (:Interest {interest: 'Cycling'})")
        .unwrap();

    // 20 persons in NYC (ages 20..=39), 10 in SF (ages 25..=34).
    conn.query(
        "UNWIND range(1, 20) AS i \
         MATCH (c:City {city: 'NYC'}), (int:Interest {interest: CASE WHEN i <= 12 THEN 'Rust' ELSE 'Cycling' END}) \
         CREATE (p:Person {id: i, age: 19 + i, gender: CASE WHEN i % 2 = 0 THEN 'Male' ELSE 'Female' END}) \
         CREATE (p)-[:LIVES_IN]->(c) \
         CREATE (p)-[:HAS_INTEREST]->(int)",
    )
    .unwrap();
    conn.query(
        "UNWIND range(21, 30) AS i \
         MATCH (c:City {city: 'SF'}), (int:Interest {interest: CASE WHEN i <= 25 THEN 'Rust' ELSE 'Cycling' END}) \
         CREATE (p:Person {id: i, age: 4 + i, gender: CASE WHEN i % 2 = 0 THEN 'Male' ELSE 'Female' END}) \
         CREATE (p)-[:LIVES_IN]->(c) \
         CREATE (p)-[:HAS_INTEREST]->(int)",
    )
    .unwrap();
}

fn assert_morsel_pipeline(result: &relate::QueryResult, label: &str) {
    let root = plan(result);
    assert!(
        find_node_where(root, |n| n.details.contains("MorselPipeline")).is_some(),
        "{label} must run on MorselPipeline (not Walker): {root:#?}"
    );
    assert!(
        find_node_where(root, |n| n.details.contains("strategy: Walker")).is_none(),
        "{label} must not fall back to Walker: {root:#?}"
    );
}

#[test]
fn q5_q6_q7_with_and_comma_forms_merge_onto_morsel_pipeline_with_identical_results() {
    let mut conn = connection();
    seed_social_network_mini(&mut conn);

    let q5_params = || {
        BTreeMap::from([
            ("interest".to_string(), Value::String("rust".into())),
            ("gender".to_string(), Value::String("male".into())),
            ("city".to_string(), Value::String("NYC".into())),
            ("country".to_string(), Value::String("US".into())),
        ])
    };
    let q5_with = conn
        .query_with_params(
            "PROFILE MATCH (p:Person)-[:HAS_INTEREST]->(i:Interest) \
             WHERE toLower(i.interest) = toLower($interest) AND toLower(p.gender) = toLower($gender) \
             WITH p, i \
             MATCH (p)-[:LIVES_IN]->(c:City) \
             WHERE c.city = $city AND c.country = $country \
             RETURN count(p) AS numPersons",
            q5_params(),
        )
        .unwrap();
    let q5_comma = conn
        .query_with_params(
            "PROFILE MATCH (p:Person)-[:HAS_INTEREST]->(i:Interest), (p)-[:LIVES_IN]->(c:City) \
             WHERE toLower(i.interest) = toLower($interest) AND toLower(p.gender) = toLower($gender) \
               AND c.city = $city AND c.country = $country \
             RETURN count(p) AS numPersons",
            q5_params(),
        )
        .unwrap();
    assert_eq!(q5_with.rows, vec![vec![Value::Int(6)]]);
    assert_eq!(q5_with.rows, q5_comma.rows);
    assert_morsel_pipeline(&q5_with, "Q5 WITH");
    assert_morsel_pipeline(&q5_comma, "Q5 comma");

    let q6_params = || {
        BTreeMap::from([
            ("interest".to_string(), Value::String("rust".into())),
            ("gender".to_string(), Value::String("male".into())),
        ])
    };
    let q6_with = conn
        .query_with_params(
            "PROFILE MATCH (p:Person)-[:HAS_INTEREST]->(i:Interest) \
             WHERE toLower(i.interest) = toLower($interest) AND toLower(p.gender) = toLower($gender) \
             WITH p, i \
             MATCH (p)-[:LIVES_IN]->(c:City) \
             RETURN count(p) AS numPersons, c.city AS city, c.country AS country \
             ORDER BY numPersons DESC, city LIMIT 5",
            q6_params(),
        )
        .unwrap();
    let q6_comma = conn
        .query_with_params(
            "PROFILE MATCH (p:Person)-[:HAS_INTEREST]->(i:Interest), (p)-[:LIVES_IN]->(c:City) \
             WHERE toLower(i.interest) = toLower($interest) AND toLower(p.gender) = toLower($gender) \
             RETURN count(p) AS numPersons, c.city AS city, c.country AS country \
             ORDER BY numPersons DESC, city LIMIT 5",
            q6_params(),
        )
        .unwrap();
    assert_eq!(q6_with.rows, q6_comma.rows);
    assert_eq!(q6_with.rows.len(), 2);
    assert_morsel_pipeline(&q6_with, "Q6 WITH");
    assert_morsel_pipeline(&q6_comma, "Q6 comma");

    let q7_params = || {
        BTreeMap::from([
            ("age_lower".to_string(), Value::Int(22)),
            ("age_upper".to_string(), Value::Int(35)),
            ("country".to_string(), Value::String("US".into())),
            ("interest".to_string(), Value::String("rust".into())),
        ])
    };
    let q7_with = conn
        .query_with_params(
            "PROFILE MATCH (p:Person)-[:LIVES_IN]->(:City)-[:CITY_IN]->(s:State) \
             WHERE p.age >= $age_lower AND p.age <= $age_upper AND s.country = $country \
             WITH p, s \
             MATCH (p)-[:HAS_INTEREST]->(i:Interest) \
             WHERE toLower(i.interest) = toLower($interest) \
             RETURN count(p) AS numPersons, s.state AS state, s.country AS country \
             ORDER BY numPersons DESC LIMIT 1",
            q7_params(),
        )
        .unwrap();
    let q7_comma = conn
        .query_with_params(
            "PROFILE MATCH (p:Person)-[:LIVES_IN]->(:City)-[:CITY_IN]->(s:State), (p)-[:HAS_INTEREST]->(i:Interest) \
             WHERE p.age >= $age_lower AND p.age <= $age_upper AND s.country = $country \
               AND toLower(i.interest) = toLower($interest) \
             RETURN count(p) AS numPersons, s.state AS state, s.country AS country \
             ORDER BY numPersons DESC LIMIT 1",
            q7_params(),
        )
        .unwrap();
    // Perturbation: reversed comma order with literals.
    let q7_comma_rev = conn
        .query(
            "PROFILE MATCH (i:Interest)<-[:HAS_INTEREST]-(p:Person), (s:State)<-[:CITY_IN]-(:City)<-[:LIVES_IN]-(p) \
             WHERE p.age >= 22 AND p.age <= 35 AND s.country = 'US' AND toLower(i.interest) = 'rust' \
             RETURN count(p) AS numPersons, s.state AS state, s.country AS country \
             ORDER BY numPersons DESC LIMIT 1",
        )
        .unwrap();
    assert_eq!(q7_with.rows, q7_comma.rows);
    assert_eq!(q7_with.rows, q7_comma_rev.rows);
    assert_eq!(
        q7_with.rows,
        vec![vec![
            Value::Int(10),
            Value::String("NY".into()),
            Value::String("US".into()),
        ]]
    );
    assert_morsel_pipeline(&q7_with, "Q7 WITH");
    assert_morsel_pipeline(&q7_comma, "Q7 comma");
    assert_morsel_pipeline(&q7_comma_rev, "Q7 comma reversed");
}

#[test]
fn passthrough_with_erasure_preserves_relationship_uniqueness_and_scope() {
    let mut conn = connection();
    conn.query("CREATE (a:N {id: 1})-[:KNOWS]->(b:N {id: 2})")
        .unwrap();

    // Same relationship type across WITH: backtracking across the same edge
    // `(a)-[:KNOWS]-(b) WITH b MATCH (b)-[:KNOWS]-(c)` MUST remain allowed!
    let same_type = conn
        .query("MATCH (a:N {id: 1})-[:KNOWS]-(b:N) WITH b MATCH (b)-[:KNOWS]-(c:N) RETURN c.id")
        .unwrap();
    assert_eq!(same_type.rows, vec![vec![Value::Int(1)]]);

    // Untyped relationship across WITH: backtracking MUST remain allowed!
    let untyped = conn
        .query("MATCH (a:N {id: 1})-[r]-(b:N) WITH b MATCH (b)-[r2]-(c:N) RETURN c.id")
        .unwrap();
    assert_eq!(untyped.rows, vec![vec![Value::Int(1)]]);

    // Dropped variable `a` rebound fresh in MATCH 2: must NOT join on dropped `a`!
    conn.query("CREATE (:N {id: 3})").unwrap();
    conn.query("MATCH (b:N {id: 2}), (c:N {id: 3}) CREATE (b)-[:LIKES]->(c)")
        .unwrap();
    let rebound = conn
        .query(
            "MATCH (a:N {id: 1})-[:KNOWS]->(b:N) \
             WITH b \
             MATCH (b)-[:LIKES]->(a:N) \
             RETURN a.id",
        )
        .unwrap();
    assert_eq!(rebound.rows, vec![vec![Value::Int(3)]]);

    // RETURN * after WITH dropping `a`: must NOT expose `a`!
    let star = conn
        .query(
            "MATCH (a:N {id: 1})-[:KNOWS]->(b:N) \
             WITH b \
             MATCH (b)-[:LIKES]->(c:N) \
             RETURN *",
        )
        .unwrap();
    assert_eq!(star.header.columns, vec!["b", "c"]);
}
