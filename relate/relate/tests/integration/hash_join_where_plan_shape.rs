//! `PROFILE` plan-shape and differential proofs for compiling `WHERE` conjuncts
//! into `NodeBytecode` on `MATCH ... WHERE ... WITH ... MATCH` join build sides
//! (REL8-3264).

use std::collections::BTreeMap;

use crate::common;

use common::plan::{plan, rung};
use common::rows::{run, run_with_params};
use relate::{Connection, KernelRung, PlanNode, Value};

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

/// Find the deepest `Expand` node in `node` (the first `MATCH` / join build
/// side of a `MATCH ... WITH ... MATCH` plan).
fn deepest_expand(node: &PlanNode) -> Option<&PlanNode> {
    for child in &node.children {
        if let Some(found) = deepest_expand(child) {
            return Some(found);
        }
    }
    (node.operator == "Expand").then_some(node)
}

fn assert_build_side_on_chain_rung(
    c: &mut Connection,
    query: &str,
    params: &BTreeMap<String, Value>,
    expected_hops: usize,
) {
    let result = run_with_params(c, &format!("PROFILE {query}"), params.clone());
    let tree = plan(&result);
    let expand = deepest_expand(tree)
        .unwrap_or_else(|| panic!("expected Expand operator in plan for `{query}`: {tree:#?}"));
    let got_rung = rung(expand);
    let expected = Some(KernelRung::Chain {
        hops: expected_hops,
    });
    assert_eq!(
        got_rung, expected,
        "query `{query}` build-side Expand fell back from `{expected:?}` to `{got_rung:?}`; plan: {tree:#?}"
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
        assert_eq!(run_with_params(&mut c, q, params.clone()).rows, expected);
        assert_build_side_on_chain_rung(&mut c, q, &params, 1);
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
    for q in [base, reversed] {
        assert_eq!(run_with_params(&mut c, q, params.clone()).rows, expected);
        assert_build_side_on_chain_rung(&mut c, q, &params, 2);
    }

    // Inline WHERE on a 2-hop WITH-projected join build side also stays on the
    // chain rung.
    let inline = "MATCH (p:Person WHERE p.age >= $age_lower AND p.age <= $age_upper)-[:LIVES_IN]->(:City)-[:CITY_IN]->(s:State WHERE s.country = $country) \
                  WITH p, s \
                  MATCH (p)-[:HAS_INTEREST]->(i:Interest WHERE toLower(i.interest) = toLower($interest)) \
                  RETURN s.state AS state, count(p) AS numPersons \
                  ORDER BY state";
    assert_eq!(
        run_with_params(&mut c, inline, params.clone()).rows,
        expected
    );
    assert_build_side_on_chain_rung(&mut c, inline, &params, 2);
}
