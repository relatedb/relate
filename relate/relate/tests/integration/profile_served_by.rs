//! PROFILE names the index that served an operator (ADR-0957): the operator
//! whose lookups an index answered carries `served by <index>` in its
//! details, the same for every syntactic spelling of the predicate, and an
//! operator no index served carries none, so "no index served this" is read
//! off the plan and not inferred from timing.

use std::collections::BTreeMap;

use crate::common;

use common::fixtures::connection;
use common::plan::{find_nodes_where, plan};
use common::rows::{run, run_with_params};
use relate::{Connection, Value};

/// The text an operator's `Details` carries ahead of the index names; the
/// one spelling the assertions search for.
const SERVED_BY: &str = "served by ";

/// Every `served by …` entry the PROFILE tree of `query` carries, one per
/// operator that names an index.
fn served_by(c: &mut Connection, query: &str, params: BTreeMap<String, Value>) -> Vec<String> {
    let res = run_with_params(c, &format!("PROFILE {query}"), params);
    find_nodes_where(plan(&res), |n| n.details.contains(SERVED_BY))
        .into_iter()
        .filter_map(|n| {
            n.details
                .split_once(SERVED_BY)
                .map(|(_, tail)| tail.to_string())
        })
        .collect()
}

/// `query` PROFILEs with an operator that names an index starting `index`.
fn assert_served(c: &mut Connection, query: &str, params: BTreeMap<String, Value>, index: &str) {
    let served = served_by(c, query, params);
    assert!(
        served.iter().any(|s| s.starts_with(index)),
        "{query}: expected {index}, got {served:?}"
    );
}

/// `query` PROFILEs with no operator naming an index.
fn assert_unserved(c: &mut Connection, query: &str) {
    assert_eq!(
        served_by(c, query, BTreeMap::new()),
        Vec::<String>::new(),
        "{query}"
    );
}

fn people() -> Connection {
    let mut c = connection();
    run(
        &mut c,
        "CREATE INDEX person_name FOR (n:Person) ON (n.name)",
    );
    run(&mut c, "CREATE INDEX person_age FOR (n:Person) ON (n.age)");
    run(
        &mut c,
        "UNWIND range(1, 50) AS i CREATE (:Person {name: 'p' + toString(i), age: i, bio: 'x'})",
    );
    run(
        &mut c,
        "MATCH (a:Person {name: 'p1'}), (b:Person {name: 'p2'}) CREATE (a)-[:KNOWS]->(b)",
    );
    c
}

/// Every spelling of an equality lookup lands on the one index: literal and
/// `$param`, inline and clause `WHERE`, the map form, a mirrored operand and
/// a reversed pattern direction behind an expand.
#[test]
fn every_spelling_of_an_equality_lookup_names_the_same_index() {
    let mut c = people();
    let param = BTreeMap::from([("n".to_string(), Value::String("p7".into()))]);
    let spellings = [
        ("MATCH (n:Person {name: 'p7'}) RETURN n", BTreeMap::new()),
        (
            "MATCH (n:Person) WHERE n.name = 'p7' RETURN n",
            BTreeMap::new(),
        ),
        (
            "MATCH (n:Person WHERE n.name = 'p7') RETURN n",
            BTreeMap::new(),
        ),
        (
            "MATCH (n:Person) WHERE 'p7' = n.name RETURN n",
            BTreeMap::new(),
        ),
        ("MATCH (n:Person) WHERE n.name = $n RETURN n", param.clone()),
        (
            "MATCH (m:Person)-[:KNOWS]->(n:Person {name: 'p2'}) RETURN m",
            BTreeMap::new(),
        ),
        (
            "MATCH (n:Person {name: 'p2'})<-[:KNOWS]-(m:Person) RETURN m",
            BTreeMap::new(),
        ),
    ];
    for (query, params) in spellings {
        assert_served(&mut c, query, params, ":Person(name)");
    }
}

/// A comparison window names the range index it walked.
#[test]
fn a_range_window_names_its_index() {
    let mut c = people();
    for query in [
        "MATCH (n:Person) WHERE n.age > 40 RETURN count(n)",
        "MATCH (n:Person) WHERE 40 < n.age RETURN count(n)",
        "MATCH (n:Person WHERE n.age > 40) RETURN count(n)",
    ] {
        assert_served(&mut c, query, BTreeMap::new(), ":Person(age)");
    }
}

/// An operator no index served says nothing: a label scan, a predicate on an
/// unindexed property, and a statement with no lookup at all.
#[test]
fn an_operator_no_index_served_names_none() {
    let mut c = people();
    for query in [
        "MATCH (n:Person) RETURN count(n)",
        "MATCH (n:Person) WHERE n.bio = 'x' RETURN count(n)",
        "UNWIND range(1, 3) AS i RETURN i",
    ] {
        assert_unserved(&mut c, query);
    }
}

/// The attribution is what the lookup did, not what the planner narrated: a
/// predicate the index cannot serve (a function over the property) is
/// narrated as a scan and names no index.
#[test]
fn a_predicate_the_index_cannot_serve_names_none() {
    let mut c = people();
    assert_unserved(
        &mut c,
        "MATCH (n:Person) WHERE toLower(n.name) = 'p7' RETURN n",
    );
}

/// A TEXT index names itself for a substring predicate.
#[test]
fn a_text_index_names_itself() {
    let mut c = connection();
    run(
        &mut c,
        "CREATE TEXT INDEX doc_title FOR (d:Doc) ON (d.title)",
    );
    run(
        &mut c,
        "UNWIND range(1, 30) AS i CREATE (:Doc {title: 'title ' + toString(i)})",
    );
    assert_served(
        &mut c,
        "MATCH (d:Doc) WHERE d.title CONTAINS 'title 2' RETURN count(d)",
        BTreeMap::new(),
        ":Doc(title)",
    );
}

/// A POINT index is named by its catalog name.
#[test]
fn a_point_index_names_itself_by_name() {
    let mut c = connection();
    run(
        &mut c,
        "CREATE POINT INDEX city_loc FOR (c:City) ON (c.location)",
    );
    run(
        &mut c,
        "UNWIND range(0, 30) AS i CREATE (:City {location: point({latitude: 10.0 + i, longitude: 20.0})})",
    );
    assert_served(
        &mut c,
        "MATCH (c:City) WHERE point.withinBBox(c.location, \
         point({latitude: 11.0, longitude: 19.0}), point({latitude: 14.0, longitude: 21.0})) \
         RETURN count(c)",
        BTreeMap::new(),
        "city_loc",
    );
}

/// A fulltext index is named by its catalog name on the `SEARCH` operator
/// and on the procedure call.
#[test]
fn a_fulltext_index_names_itself_for_search_and_the_procedure() {
    let mut c = connection();
    run(
        &mut c,
        "CREATE FULLTEXT INDEX doc_ft FOR (d:Doc) ON EACH [d.body]",
    );
    run(
        &mut c,
        "UNWIND range(1, 20) AS i CREATE (:Doc {body: 'alpha ' + toString(i)})",
    );
    for query in [
        "MATCH (d:Doc) SEARCH d IN (FULLTEXT INDEX doc_ft FOR 'alpha' LIMIT 5) RETURN d",
        "CALL db.index.fulltext.queryNodes('doc_ft', 'alpha') YIELD node RETURN node",
    ] {
        assert_served(&mut c, query, BTreeMap::new(), "doc_ft");
    }
}

/// A VECTOR index is named on its `SEARCH` operator, whichever path served.
#[test]
fn a_vector_index_names_itself_for_search() {
    let mut c = connection();
    run(
        &mut c,
        "CREATE VECTOR INDEX doc_vec FOR (n:Doc) ON (n.emb) OPTIONS {indexConfig: \
         {`vector.dimensions`: 3, `vector.similarity_function`: 'cosine'}}",
    );
    run(
        &mut c,
        "UNWIND range(1, 10) AS i CREATE (:Doc {emb: [1.0, i * 0.1, 0.5]})",
    );
    assert_served(
        &mut c,
        "MATCH (n:Doc) SEARCH n IN (VECTOR INDEX doc_vec FOR [1.0, 0.5, 0.5] LIMIT 3) RETURN n",
        BTreeMap::new(),
        "doc_vec",
    );
}

/// Attribution is per statement: an index that served an earlier statement is
/// not named by a later one that used none, and EXPLAIN (which runs nothing)
/// names no index at all.
#[test]
fn attribution_does_not_leak_across_statements_or_into_explain() {
    let mut c = people();
    assert_served(
        &mut c,
        "MATCH (n:Person {name: 'p7'}) RETURN n",
        BTreeMap::new(),
        ":Person(name)",
    );
    assert_unserved(&mut c, "MATCH (n:Person) RETURN count(n)");
    let explained = run(&mut c, "EXPLAIN MATCH (n:Person {name: 'p7'}) RETURN n");
    assert!(
        find_nodes_where(plan(&explained), |n| n.details.contains(SERVED_BY)).is_empty(),
        "EXPLAIN executes nothing, so no operator names an index"
    );
}

/// A resolved index that no lookup ran against is not named: a `SEARCH` with no
/// driving row validates its query row-invariantly and never reaches the index.
#[test]
fn a_search_that_runs_no_lookup_names_no_index() {
    let mut c = connection();
    run(
        &mut c,
        "CREATE FULLTEXT INDEX doc_ft FOR (d:Doc) ON EACH [d.body]",
    );
    run(
        &mut c,
        "CREATE VECTOR INDEX doc_vec FOR (n:Doc) ON (n.emb) OPTIONS {indexConfig: \
         {`vector.dimensions`: 3, `vector.similarity_function`: 'cosine'}}",
    );
    for query in [
        "UNWIND [] AS x MATCH (d:Doc) SEARCH d IN (FULLTEXT INDEX doc_ft FOR 'alpha' LIMIT 5) RETURN d",
        "UNWIND [] AS x MATCH (d:Doc) \
         SEARCH d IN (VECTOR INDEX doc_vec FOR [1.0, 0.5, 0.5] LIMIT 3) RETURN d",
    ] {
        assert_unserved(&mut c, query);
    }
}
