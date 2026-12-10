//! `PROFILE` plan-shape and differential proofs for compiling `WHERE` conjuncts
//! into `NodeBytecode` on `MATCH ... WHERE ... WITH ... MATCH` join build sides
//! (REL8-3264).

use std::collections::BTreeMap;

use crate::common;

use common::plan::{find_nodes, plan, rung};
use common::rows::{run, run_with_params};
use relate::{Connection, KernelRung, Value};

fn build_social_graph() -> Connection {
    let mut c = common::fixtures::connection();
    run(
        &mut c,
        "CREATE
            (uk:Country {country: 'United Kingdom'}),
            (us:Country {country: 'United States'}),
            (ldn_s:State {state: 'England', country: 'United Kingdom'}),
            (ca:State {state: 'California', country: 'United States'}),
            (tx:State {state: 'Texas', country: 'United States'}),
            (london:City {city: 'London', country: 'United Kingdom'}),
            (sf:City {city: 'San Francisco', country: 'United States'}),
            (austin:City {city: 'Austin', country: 'United States'}),
            (london)-[:CITY_IN]->(ldn_s)-[:STATE_IN]->(uk),
            (sf)-[:CITY_IN]->(ca)-[:STATE_IN]->(us),
            (austin)-[:CITY_IN]->(tx)-[:STATE_IN]->(us),
            (dining:Interest {interest: 'Fine Dining'}),
            (tennis:Interest {interest: 'Tennis'}),
            (photo:Interest {interest: 'Photography'}),
            (p1:Person {name: 'Alice', gender: 'Female', age: 25}),
            (p2:Person {name: 'Bob', gender: 'Male', age: 28}),
            (p3:Person {name: 'Charlie', gender: 'MALE', age: 24}),
            (p4:Person {name: 'Dana', gender: 'female', age: 29}),
            (p5:Person {name: 'Eve', gender: 'Female', age: 40}),
            (p1)-[:LIVES_IN]->(sf),
            (p2)-[:LIVES_IN]->(london),
            (p3)-[:LIVES_IN]->(london),
            (p4)-[:LIVES_IN]->(austin),
            (p5)-[:LIVES_IN]->(sf),
            (p1)-[:HAS_INTEREST]->(tennis),
            (p1)-[:HAS_INTEREST]->(photo),
            (p2)-[:HAS_INTEREST]->(dining),
            (p3)-[:HAS_INTEREST]->(dining),
            (p4)-[:HAS_INTEREST]->(tennis),
            (p4)-[:HAS_INTEREST]->(photo),
            (p5)-[:HAS_INTEREST]->(photo)",
    );
    c
}

fn assert_case(
    c: &mut Connection,
    query: &str,
    params: &BTreeMap<String, Value>,
    expected_rows: &[Vec<Value>],
    expected_hops: usize,
) {
    let result = run_with_params(c, &format!("PROFILE {query}"), params.clone());
    assert_eq!(result.rows, expected_rows, "row mismatch for `{query}`");
    let tree = plan(&result);
    let expands = find_nodes(tree, "Expand");
    let first_match = expands
        .last()
        .unwrap_or_else(|| panic!("expected Expand operator in plan for `{query}`: {tree:#?}"));
    let got_rung = rung(first_match);
    let expected = Some(KernelRung::Chain {
        hops: expected_hops,
    });
    assert_eq!(
        got_rung, expected,
        "query `{query}` first-MATCH Expand fell back from `{expected:?}` to `{got_rung:?}`; plan: {tree:#?}"
    );
}

#[test]
fn with_projected_match_compiles_where_into_node_bytecode_and_perturbations() {
    let mut c = build_social_graph();
    let mut params = BTreeMap::new();
    params.insert("interest".to_string(), Value::String("fine dining".into()));
    params.insert("gender".to_string(), Value::String("male".into()));
    params.insert("city".to_string(), Value::String("London".into()));
    params.insert(
        "country".to_string(),
        Value::String("United Kingdom".into()),
    );

    let base = "MATCH (p:Person)-[:HAS_INTEREST]->(i:Interest) \
                WHERE toLower(i.interest) = toLower($interest) AND toLower(p.gender) = toLower($gender) \
                WITH p, i \
                MATCH (p)-[:LIVES_IN]->(c:City) \
                WHERE c.city = $city AND c.country = $country \
                RETURN count(p) AS numPersons";
    let literal = "MATCH (p:Person)-[:HAS_INTEREST]->(i:Interest) \
                   WHERE toLower(i.interest) = 'fine dining' AND toLower(p.gender) = 'male' \
                   WITH p, i \
                   MATCH (p)-[:LIVES_IN]->(c:City) \
                   WHERE c.city = 'London' AND c.country = 'United Kingdom' \
                   RETURN count(p) AS numPersons";
    let inline = "MATCH (p:Person WHERE toLower(p.gender) = toLower($gender))-[:HAS_INTEREST]->(i:Interest WHERE toLower(i.interest) = toLower($interest)) \
                  WITH p, i \
                  MATCH (p)-[:LIVES_IN]->(c:City {city: $city, country: $country}) \
                  RETURN count(p) AS numPersons";
    let reversed = "MATCH (i:Interest)<-[:HAS_INTEREST]-(p:Person) \
                    WHERE toLower($interest) = toLower(i.interest) AND toLower($gender) = toLower(p.gender) \
                    WITH p, i \
                    MATCH (c:City)<-[:LIVES_IN]-(p) \
                    WHERE c.city = $city AND c.country = $country \
                    RETURN count(p) AS numPersons";

    let expected = vec![vec![Value::Int(2)]];
    for q in [base, literal, inline, reversed] {
        assert_case(&mut c, q, &params, &expected, 1);
    }
}

#[test]
fn two_hop_with_projected_match_and_expression_projection_stay_on_chain_rung() {
    let mut c = build_social_graph();
    let mut params = BTreeMap::new();
    params.insert("country".to_string(), Value::String("United States".into()));
    params.insert("age_lower".to_string(), Value::Int(23));
    params.insert("age_upper".to_string(), Value::Int(30));
    params.insert("interest".to_string(), Value::String("photography".into()));

    let base = "MATCH (p:Person)-[:LIVES_IN]->(:City)-[:CITY_IN]->(s:State) \
                WHERE p.age >= $age_lower AND p.age <= $age_upper AND s.country = $country \
                WITH p, s \
                MATCH (p)-[:HAS_INTEREST]->(i:Interest) \
                WHERE toLower(i.interest) = toLower($interest) \
                RETURN s.state AS state, count(p) AS numPersons \
                ORDER BY state";
    let reversed = "MATCH (s:State)<-[:CITY_IN]-(:City)<-[:LIVES_IN]-(p:Person) \
                    WHERE $age_lower <= p.age AND $age_upper >= p.age AND $country = s.country \
                    WITH p, s \
                    MATCH (i:Interest)<-[:HAS_INTEREST]-(p) \
                    WHERE toLower($interest) = toLower(i.interest) \
                    RETURN s.state AS state, count(p) AS numPersons \
                    ORDER BY state";

    let expected = vec![
        vec![Value::String("California".into()), Value::Int(1)],
        vec![Value::String("Texas".into()), Value::Int(1)],
    ];
    let inline = "MATCH (p:Person WHERE p.age >= $age_lower AND p.age <= $age_upper)-[:LIVES_IN]->(:City)-[:CITY_IN]->(s:State WHERE s.country = $country) \
                  WITH p, s \
                  MATCH (p)-[:HAS_INTEREST]->(i:Interest WHERE toLower(i.interest) = toLower($interest)) \
                  RETURN s.state AS state, count(p) AS numPersons \
                  ORDER BY state";
    for q in [base, reversed, inline] {
        assert_case(&mut c, q, &params, &expected, 2);
    }
}

#[test]
fn cross_clause_hash_join_engages_with_node_bytecode_on_both_sides() {
    let mut c = common::fixtures::connection();
    run(
        &mut c,
        "CREATE (dining:Interest {interest: 'Fine Dining'}),
                (tennis:Interest {interest: 'Tennis'})
         WITH dining, tennis
         UNWIND range(1, 30) AS cid
         CREATE (:City {
             city: CASE WHEN cid = 1 THEN 'London' ELSE 'City' + toString(cid) END,
             country: CASE WHEN cid = 1 THEN 'United Kingdom' ELSE 'Other' END
         })",
    );
    run(
        &mut c,
        "MATCH (dining:Interest {interest: 'Fine Dining'}),
               (tennis:Interest {interest: 'Tennis'}),
               (london:City {city: 'London'}),
               (other:City {city: 'City2'})
         WITH dining, tennis, london, other
         UNWIND range(1, 600) AS k
         CREATE (p:Person {
             name: 'P' + toString(k),
             gender: CASE WHEN k % 2 = 0 THEN 'Male' ELSE 'Female' END
         })
         WITH p,
              CASE WHEN k <= 480 THEN dining ELSE tennis END AS intr,
              CASE WHEN k % 10 = 0 THEN london ELSE other END AS city
         CREATE (p)-[:HAS_INTEREST]->(intr)
         CREATE (p)-[:LIVES_IN]->(city)",
    );

    let mut params = BTreeMap::new();
    params.insert("interest".to_string(), Value::String("fine dining".into()));
    params.insert("gender".to_string(), Value::String("male".into()));
    params.insert("city".to_string(), Value::String("London".into()));
    params.insert(
        "country".to_string(),
        Value::String("United Kingdom".into()),
    );

    let q = "MATCH (p:Person)-[:HAS_INTEREST]->(i:Interest) \
             WHERE toLower(i.interest) = toLower($interest) AND toLower(p.gender) = toLower($gender) \
             WITH p, i \
             MATCH (p)-[:LIVES_IN]->(c:City) \
             WHERE c.city = $city AND c.country = $country \
             RETURN count(p) AS numPersons";
    // k in 1..=480 with k % 2 == 0 and k % 10 == 0 => multiples of 10 in 1..=480 => 48 persons
    let result = run_with_params(&mut c, &format!("PROFILE {q}"), params);
    assert_eq!(result.rows, vec![vec![Value::Int(48)]]);
    let tree = plan(&result);
    let expands = find_nodes(tree, "Expand");
    assert_eq!(expands.len(), 2, "expected two Expand clauses: {tree:#?}");
    assert_eq!(
        rung(expands[1]),
        Some(KernelRung::Chain { hops: 1 }),
        "first MATCH must run on Chain(1) NodeBytecode: {tree:#?}"
    );
    assert!(
        expands[0].details.contains("HashJoinCrossClause")
            || expands[0]
                .metrics
                .as_ref()
                .is_some_and(|m| m.hash_join.probe_rows > 0),
        "second MATCH must engage HashJoinCrossClause at 240 entering rows: {tree:#?}"
    );
}
