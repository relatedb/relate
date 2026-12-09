use relate_ir::CallScope;
use relate_names::SmallName;

use super::{call_subquery_export_columns, clause_declared_names, scope_names_before_return};

#[test]
fn call_subquery_export_columns_covers_nested_call_show_when_and_next() {
    let incoming = vec!["n".to_string()];
    let scope = CallScope::Vars(vec![SmallName::from_name("n")]);
    let extract_body = |cypher: &str| {
        let query = relate_front::parse_and_lower(cypher).expect("lowers");
        for clause in &query.parts[0].clauses {
            if let relate_ir::Clause::CallSubquery { query, .. } = clause {
                return (**query).clone();
            }
        }
        panic!("expected CALL subquery in {cypher}");
    };

    for (label, cypher, expected) in [
        (
            "nested CALL + RETURN *",
            "MATCH (n:L1) OPTIONAL CALL (n) { CALL (n) { MATCH (m:L2) RETURN m AS p } RETURN * } RETURN n, p",
            vec!["p"],
        ),
        (
            "SHOW YIELD + RETURN *",
            "MATCH (n:L1) OPTIONAL CALL (n) { SHOW CONSTRAINTS YIELD name RETURN * } RETURN n, name",
            vec!["name"],
        ),
        (
            "WHEN/ELSE body",
            "MATCH (n:L1) OPTIONAL CALL (n) { WHEN true THEN { MATCH (m:L2) RETURN m AS p } ELSE { MATCH (m:L2) RETURN m AS p } } RETURN n, p",
            vec!["p"],
        ),
        (
            "concluding inner CALL",
            "MATCH (n:L1) OPTIONAL CALL (n) { CALL (n) { MATCH (m:L2) RETURN m AS p } } RETURN n, p",
            vec!["p"],
        ),
        (
            "UNION + NEXT + RETURN *",
            "MATCH (n:L1) OPTIONAL CALL (n) { MATCH (m:L2) RETURN m AS p UNION MATCH (m:L3) RETURN m AS p NEXT RETURN * } RETURN n, p",
            vec!["p"],
        ),
    ] {
        let body = extract_body(cypher);
        let cols = call_subquery_export_columns(&body, &scope, &incoming)
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        assert_eq!(cols, expected, "{label}");
    }
}

#[test]
fn scope_names_before_return_carries_seed_call_report_status_and_show() {
    let q = relate_front::parse_and_lower(
        "MATCH (n:L2) CALL (n) { RETURN n AS p } IN TRANSACTIONS ON ERROR CONTINUE REPORT STATUS AS s SHOW CONSTRAINTS YIELD name RETURN *",
    )
    .expect("lowers");
    let mut names = scope_names_before_return(&q.parts[0].clauses, vec!["seed_col".into()])
        .expect("scope names");
    names.sort();
    assert_eq!(names, vec!["n", "name", "p", "s", "seed_col"]);

    // A WITH clause replaces the running scope, including any NEXT seed.
    let q_with = relate_front::parse_and_lower("WITH 1 AS only_me RETURN *").expect("lowers");
    let names = scope_names_before_return(&q_with.parts[0].clauses, vec!["dropped".into()])
        .expect("scope names");
    assert_eq!(names, vec!["only_me"]);
}

#[test]
fn clause_declared_names_covers_shallow_bindings_catalog_status_and_projections() {
    let q = relate_front::parse_and_lower(
        "MATCH (n:L1) CALL (n) { RETURN n AS inner_p } IN TRANSACTIONS ON ERROR CONTINUE REPORT STATUS AS s SHOW CONSTRAINTS YIELD name WITH *, n AS out_n RETURN out_n AS final_n",
    )
    .expect("lowers");
    let clauses = &q.parts[0].clauses;
    assert_eq!(clause_declared_names(&clauses[0]), vec!["n"]);
    // CallSubquery is shallow: reports its own REPORT STATUS variable only,
    // not nested body names (walk_plan visits nested clauses separately).
    assert_eq!(clause_declared_names(&clauses[1]), vec!["s"]);
    assert_eq!(clause_declared_names(&clauses[2]), vec!["name"]);
    assert_eq!(clause_declared_names(&clauses[3]), vec!["out_n"]);
    assert_eq!(clause_declared_names(&clauses[4]), vec!["final_n"]);
}
