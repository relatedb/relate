//! ADR-0797: an explicit transaction checks property-existence constraints
//! at its commit, not at each statement. Inside the open transaction a
//! violating write succeeds, later reads see it, a repair makes the commit
//! pass; a commit over an unrepaired violation fails and rolls the
//! transaction back. Auto-commit statements, uniqueness, and the pipelined
//! write batch keep their statement-time checks.

use relate::{Connection, Value};

use crate::common;
use common::{rows, run};

fn node_connection() -> Connection {
    let mut c = common::connection();
    run(&mut c, "CREATE (:A {prop: 42})");
    run(
        &mut c,
        "CREATE CONSTRAINT FOR (a:A) REQUIRE a.prop IS NOT NULL",
    );
    c
}

fn rel_connection() -> Connection {
    let mut c = common::connection();
    run(&mut c, "CREATE ()-[:REL {prop: 42}]->()");
    run(
        &mut c,
        "CREATE CONSTRAINT FOR ()-[r:REL]-() REQUIRE r.prop IS NOT NULL",
    );
    c
}

fn ints(values: &[Option<i64>]) -> Vec<Vec<Value>> {
    values
        .iter()
        .map(|v| vec![v.map_or(Value::Null, Value::Int)])
        .collect()
}

/// The node case, end to end: violate, read, repair, commit.
#[test]
fn a_node_violation_is_repairable_before_the_commit() {
    let mut c = node_connection();
    c.begin().unwrap();
    run(&mut c, "CREATE (:A)");
    assert_eq!(
        rows(&mut c, "MATCH (a:A) RETURN count(a)"),
        vec![vec![Value::Int(2)]],
        "both rows are visible inside the transaction"
    );
    assert_eq!(
        rows(&mut c, "MATCH (a:A) RETURN sum(a.prop)"),
        vec![vec![Value::Int(42)]]
    );
    run(&mut c, "MATCH (a:A) WHERE a.prop IS NULL SET a.prop = 123");
    c.commit().unwrap();
    assert_eq!(
        rows(&mut c, "MATCH (a:A) RETURN a.prop ORDER BY a.prop"),
        ints(&[Some(42), Some(123)])
    );
}

/// The relationship case, the same shape.
#[test]
fn a_relationship_violation_is_repairable_before_the_commit() {
    let mut c = rel_connection();
    c.begin().unwrap();
    run(&mut c, "CREATE ()-[:REL]->()");
    assert_eq!(
        rows(&mut c, "MATCH ()-[r:REL]->() RETURN count(r)"),
        vec![vec![Value::Int(2)]]
    );
    run(
        &mut c,
        "MATCH ()-[r:REL]->() WHERE r.prop IS NULL SET r.prop = 123",
    );
    c.commit().unwrap();
    assert_eq!(
        rows(&mut c, "MATCH ()-[r:REL]->() RETURN sum(r.prop)"),
        vec![vec![Value::Int(165)]]
    );
}

/// An unrepaired violation fails the commit with the constraint's own
/// error and the transaction rolls back: nothing of it persists and the
/// connection is usable again.
#[test]
fn an_unrepaired_violation_fails_the_commit_and_rolls_back() {
    let mut c = node_connection();
    c.begin().unwrap();
    run(&mut c, "CREATE (:A)");
    run(&mut c, "CREATE (:B)");
    let err = c.commit().unwrap_err().to_string();
    assert!(err.contains("requires properties"), "{err}");
    assert!(
        !c.in_transaction(),
        "the failed commit ended the transaction"
    );
    assert_eq!(
        rows(&mut c, "MATCH (n) RETURN labels(n)[0] AS l ORDER BY l"),
        vec![vec![Value::String("A".into())]],
        "the violating transaction left nothing behind"
    );
}

/// Auto-commit keeps the statement-time check.
#[test]
fn an_auto_commit_violation_still_fails_at_the_statement() {
    let mut c = node_connection();
    let err = c.query("CREATE (:A)").unwrap_err().to_string();
    assert!(err.contains("requires properties"), "{err}");
}

/// Uniqueness stays a statement-time check inside an explicit transaction.
#[test]
fn a_uniqueness_violation_still_fails_at_the_statement_inside_a_transaction() {
    let mut c = common::connection();
    run(&mut c, "CREATE CONSTRAINT FOR (a:U) REQUIRE a.k IS UNIQUE");
    run(&mut c, "CREATE (:U {k: 1})");
    c.begin().unwrap();
    let err = c.query("CREATE (:U {k: 1})").unwrap_err().to_string();
    assert!(err.contains("ConstraintValidationFailed"), "{err}");
}

/// A transaction that writes under no existence constraint commits as
/// before, and one that repairs by deleting the violator passes too.
#[test]
fn a_violator_deleted_before_the_commit_passes() {
    let mut c = node_connection();
    c.begin().unwrap();
    run(&mut c, "CREATE (:A)");
    run(&mut c, "MATCH (a:A) WHERE a.prop IS NULL DELETE a");
    c.commit().unwrap();
    assert_eq!(
        rows(&mut c, "MATCH (a:A) RETURN count(a)"),
        vec![vec![Value::Int(1)]]
    );
}

/// A constraint created inside the transaction over violating data is a
/// creation failure at its own statement, never deferred.
#[test]
fn a_constraint_created_over_violating_data_fails_immediately() {
    let mut c = common::connection();
    c.begin().unwrap();
    run(&mut c, "CREATE (:A)");
    let err = c
        .query("CREATE CONSTRAINT FOR (a:A) REQUIRE a.prop IS NOT NULL")
        .unwrap_err()
        .to_string();
    assert!(err.contains("ConstraintCreationFailed"), "{err}");
}
