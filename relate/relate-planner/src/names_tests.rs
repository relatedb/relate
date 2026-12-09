use relate_ir::CallScope;
use relate_names::SmallName;

use super::{
    call_body_names, call_subquery_export_columns, clause_declared_names, scope_names_before_return,
};

/// The first `CALL { … }` subquery body of a statement, extracted for the
/// export-column tests.
fn extract_call_body(cypher: &str) -> relate_ir::Query {
    let query = relate_front::parse_and_lower(cypher).expect("lowers");
    for clause in &query.parts[0].clauses {
        if let relate_ir::Clause::CallSubquery { query, .. } = clause {
            return (**query).clone();
        }
    }
    panic!("expected CALL subquery in {cypher}");
}

#[test]
fn call_subquery_export_columns_covers_nested_call_show_when_and_next() {
    let incoming = vec!["n".to_string()];
    let scope = CallScope::Vars(vec![SmallName::from_name("n")]);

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
        let body = extract_call_body(cypher);
        let cols = call_subquery_export_columns(&body, &scope, &incoming)
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        assert_eq!(cols, expected, "{label}");
    }
}

// The closed-body rule at the export-column seam: a naked body imports
// only what its arms' leading importing `WITH`s pull in, so a bare body
// exports only the names the body itself binds while a `WITH *` body's
// imports ride the fold (an explicit projection exports only its own
// names — a star re-export is the collision the caller rejects). The
// `incoming` fact is derived exactly as the executor's call site derives
// it (`relate_ir::naked_leading_import_names` over the pre-CALL scope).
#[test]
fn call_subquery_export_columns_naked_body_star_exports_only_its_own_names() {
    let visible = ["n".to_string()];

    let bare =
        extract_call_body("MATCH (n:L1) OPTIONAL CALL { MATCH (m:L2) RETURN * } RETURN n.id, m");
    let incoming = relate_ir::naked_leading_import_names(&bare.parts, &visible);
    assert!(incoming.is_empty(), "a bare body imports nothing");
    let cols = call_subquery_export_columns(&bare, &CallScope::None, &incoming)
        .unwrap_or_else(|e| panic!("bare body + RETURN *: {e}"));
    assert_eq!(cols, vec!["m"], "bare body + RETURN *");

    let star_import = extract_call_body(
        "MATCH (n:L1) OPTIONAL CALL { WITH * MATCH (m:L2) RETURN m AS p } RETURN n.id, p",
    );
    let incoming = relate_ir::naked_leading_import_names(&star_import.parts, &visible);
    assert_eq!(incoming, vec!["n"], "a `WITH *` arm imports the whole row");
    let cols = call_subquery_export_columns(&star_import, &CallScope::None, &incoming)
        .unwrap_or_else(|e| panic!("WITH * + explicit RETURN: {e}"));
    assert_eq!(
        cols,
        vec!["p"],
        "the `WITH *` imports ride the fold; the projection exports its own names"
    );
}

// The two name lists a `CALL { … }` body carries: the seed the star fold
// expands (the caller-derived incoming names for a naked body or
// `CALL (*)`, the named variables for `CALL (a, b)`) and the scope
// clause's import exclusion — the same names for a scope clause (its
// imports round-trip), none for a naked body (its leading-import
// pass-through is what the collision check rejects).
#[test]
fn call_body_names_seeds_the_star_fold_and_excludes_scope_clause_imports() {
    let outer = vec!["n".to_string()];
    let (seed, imports) = call_body_names(&CallScope::None, &outer);
    assert_eq!(seed, outer, "a naked body's seed is its incoming imports");
    assert!(
        imports.is_empty(),
        "a naked body has no import exclusion set"
    );
    let (seed, imports) = call_body_names(&CallScope::Wildcard, &outer);
    assert_eq!(seed, outer, "a `CALL (*)` body's seed is the whole row");
    assert_eq!(
        imports,
        seed.iter().cloned().collect(),
        "a `CALL (*)` body's imports are its seed"
    );
    let scope = CallScope::Vars(vec![SmallName::from_name("a")]);
    let (seed, imports) = call_body_names(&scope, &["a".to_string()]);
    assert_eq!(seed, vec!["a".to_string()]);
    assert_eq!(
        imports,
        seed.iter().cloned().collect(),
        "a scope clause's imports are its seed"
    );
}

// The per-scope incoming mapping itself (`body_incoming_names`, the home
// both layers read): a naked body's arms' leading imports, the whole
// visible list for `CALL (*)`, nothing for `CALL (a, b)` — whose seed is
// the declared variable. Tested here (not in relate-ir) because the
// mapping's input is lowered statement parts, and the IR crate has no
// parser.
#[test]
fn body_incoming_names_maps_each_scope_form() {
    let parts = &extract_call_body(
        "MATCH (n:L1) OPTIONAL CALL { WITH * MATCH (m:L2) RETURN m AS p } RETURN n.id, p",
    )
    .parts;
    let visible = ["n".to_string()];
    assert_eq!(
        CallScope::None.body_incoming_names(parts, &visible),
        vec!["n"],
        "a naked body's incoming names are its arms' leading imports"
    );
    assert_eq!(
        CallScope::Wildcard.body_incoming_names(parts, &visible),
        vec!["n"],
        "a `CALL (*)` body's incoming names are the whole visible list"
    );
    assert!(
        CallScope::Vars(vec![SmallName::from_name("a")])
            .body_incoming_names(parts, &visible)
            .is_empty(),
        "a `CALL (a, b)` body's incoming names are empty — its seed is the declared variable"
    );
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
