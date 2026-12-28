//! Writes that need a node an earlier `CALL { … } IN TRANSACTIONS` row
//! deleted (REL8-4006, ADR-1067): the same-batch bodies interleave per
//! row — a `CREATE` of a relationship from the deleted node, a label
//! write on it, a `SET` whose value reads it — so the later row's write
//! meets the earlier row's deletion and refuses as it does without `IN
//! TRANSACTIONS` (the read refusal, the label guard, the
//! missing-endpoint check), where the batch pass once ran every row's
//! write clause before any row's delete. A write targeting an entity an
//! earlier **committed** batch deleted — a later batch at `OF 1 ROWS`,
//! or the outer statement after the arm — refuses with the
//! `DeletedEntityAccess` token: a committed deletion leaves the entity
//! unloadable for the new transaction. The measured control keeps its
//! agreement: a constant property write beside a delete, in one batch,
//! no-ops on both paths.

use crate::common;

use relate::Value;

use common::fixtures::connection;
use common::rows::{err_text, first_column, scalar};

/// One end-to-end refusal case: the seed statement, the statement that
/// must fail, and the fragment its error carries.
type Refusal = (&'static str, &'static str, &'static str);

/// The seed both node families share: one node per label, so the
/// `UNWIND`'s rows all bind the same node and row 2 writes to what row
/// 1 deleted.
const NODE_SEED: &str = "CREATE (:Person {name: 'Alice'}), (:Movie), (:Genre)";

fn node_refusals() -> Vec<Refusal> {
    [
        // Repro 1: a CREATE of a relationship from the node an earlier
        // row deleted — the per-row path's missing-endpoint check.
        (
            "MATCH (n1:Movie) UNWIND [1, 2] AS u \
             CALL (n1) { CREATE (n1)-[:SEQUEL_OF]->(n1) DETACH DELETE n1 } \
             IN TRANSACTIONS {batch} RETURN count(*) AS c",
            "cannot create relationship on missing node",
        ),
        // Repro 3: a SET whose value reads the node an earlier row
        // deleted — the deleted read refusal.
        (
            "UNWIND [1, 2] AS u MATCH (n:Person {name: 'Alice'}) \
             CALL (n) { SET n.name = n.name DETACH DELETE n } \
             IN TRANSACTIONS {batch} RETURN count(*) AS c",
            "cannot access properties of a deleted node",
        ),
        // A label write on the node an earlier row deleted, in both
        // clause orders — the label guard's batch-scratch arm.
        (
            "MATCH (n1:Movie) UNWIND [1, 2] AS u \
             CALL (n1) { SET n1:Sequel DETACH DELETE n1 } \
             IN TRANSACTIONS {batch} RETURN count(*) AS c",
            "cannot set or remove labels on a deleted node",
        ),
        (
            "MATCH (n1:Movie) UNWIND [1, 2] AS u \
             CALL (n1) { DETACH DELETE n1 SET n1:Sequel } \
             IN TRANSACTIONS {batch} RETURN count(*) AS c",
            "cannot set or remove labels on a deleted node",
        ),
        // A label removal on it, the mirrored REMOVE arm.
        (
            "MATCH (n1:Genre) UNWIND [1, 2] AS u \
             CALL (n1) { REMOVE n1:Genre DETACH DELETE n1 } \
             IN TRANSACTIONS {batch} RETURN count(*) AS c",
            "cannot set or remove labels on a deleted node",
        ),
    ]
    .into_iter()
    .map(|(statement, fragment)| (NODE_SEED, statement, fragment))
    .collect()
}

/// Run every same-batch refusal at the default batch size (1000 rows —
/// both `UNWIND` rows in one batch, the deletion an earlier row of the
/// same batch made) and at an explicit batch covering both rows.
#[test]
fn same_batch_writes_to_a_row_deleted_node_refuse() {
    for batch in ["OF 1000 ROWS", "OF 100 ROWS"] {
        for (seed, statement, fragment) in node_refusals() {
            let mut c = connection();
            c.query(seed).unwrap();
            let statement = statement.replace("{batch}", batch);
            let error = err_text(c.query(&statement));
            assert!(
                error.contains(fragment),
                "{statement}: expected {fragment:?}, got {error:?}"
            );
        }
    }
}

/// One committed-deletion refusal case: the body deletes on its first
/// row and commits (`OF 1 ROWS`), the second row's write — or the
/// outer statement's — targets what that transaction deleted.
fn committed_refusals() -> Vec<Refusal> {
    vec![
        // The body-internal writes at OF 1 ROWS: row 2's write targets
        // the node row 1's transaction deleted and committed.
        (
            NODE_SEED,
            "MATCH (n1:Movie) UNWIND [1, 2] AS u \
             CALL (n1) { CREATE (n1)-[:SEQUEL_OF]->(n1) DETACH DELETE n1 } \
             IN TRANSACTIONS OF 1 ROWS RETURN count(*) AS c",
            "cannot create relationship on missing node",
        ),
        (
            NODE_SEED,
            "MATCH (n1:Movie) UNWIND [1, 2] AS u \
             CALL (n1) { SET n1:Sequel DETACH DELETE n1 } \
             IN TRANSACTIONS OF 1 ROWS RETURN count(*) AS c",
            "cannot set or remove labels on a node an earlier transaction deleted",
        ),
        (
            NODE_SEED,
            "MATCH (n1:Movie) UNWIND [1, 2] AS u \
             CALL (n1) { SET n1.released = 1 DETACH DELETE n1 } \
             IN TRANSACTIONS OF 1 ROWS RETURN count(*) AS c",
            "cannot set or remove properties of a node deleted by an earlier transaction",
        ),
        (
            NODE_SEED,
            "MATCH (n1:Movie) UNWIND [1, 2] AS u \
             CALL (n1) { REMOVE n1.released DETACH DELETE n1 } \
             IN TRANSACTIONS OF 1 ROWS RETURN count(*) AS c",
            "cannot set or remove properties of a node deleted by an earlier transaction",
        ),
        (
            NODE_SEED,
            "MATCH (n1:Genre) UNWIND [1, 2] AS u \
             CALL (n1) { REMOVE n1:Genre DETACH DELETE n1 } \
             IN TRANSACTIONS OF 1 ROWS RETURN count(*) AS c",
            "cannot set or remove labels on a node an earlier transaction deleted",
        ),
        (
            NODE_SEED,
            "UNWIND [1, 2] AS u MATCH (n:Person {name: 'Alice'}) \
             CALL (n) { SET n.name = n.name DETACH DELETE n } \
             IN TRANSACTIONS OF 1 ROWS RETURN count(*) AS c",
            "cannot set or remove properties of a node deleted by an earlier transaction",
        ),
        // The outer statement's writes after the arm — repro 2's shape
        // across every write family, the default batch committing the
        // deletion before the arm returns.
        (
            NODE_SEED,
            "MATCH (n1:Genre) \
             CALL (n1) { DETACH DELETE n1 } IN TRANSACTIONS REMOVE n1:Genre",
            "cannot set or remove labels on a node an earlier transaction deleted",
        ),
        (
            NODE_SEED,
            "MATCH (n1:Genre) \
             CALL (n1) { DETACH DELETE n1 } IN TRANSACTIONS OF 1 ROWS SET n1:Genre2",
            "cannot set or remove labels on a node an earlier transaction deleted",
        ),
        (
            NODE_SEED,
            "MATCH (n1:Genre) \
             CALL (n1) { DETACH DELETE n1 } IN TRANSACTIONS SET n1.released = 1",
            "cannot set or remove properties of a node deleted by an earlier transaction",
        ),
        (
            NODE_SEED,
            "MATCH (n1:Genre) \
             CALL (n1) { DETACH DELETE n1 } IN TRANSACTIONS REMOVE n1.released",
            "cannot set or remove properties of a node deleted by an earlier transaction",
        ),
        (
            NODE_SEED,
            "MATCH (n1:Movie), (other:Genre) \
             CALL (n1) { DETACH DELETE n1 } IN TRANSACTIONS \
             CREATE (n1)-[:SEQUEL_OF]->(other)",
            "cannot create relationship on missing node",
        ),
    ]
}

/// One committed-deletion refusal over a relationship target: the body
/// deletes the relationship on its first row, the second row's
/// property write targets it.
#[test]
fn a_committed_deleted_relationship_write_refuses() {
    let mut c = connection();
    c.query("CREATE (:A)-[:R {w: 1}]->(:B)").unwrap();
    let error = err_text(c.query(
        "MATCH ()-[r:R]->() UNWIND [1, 2] AS u \
         CALL (r) { SET r.w = 1 DELETE r } IN TRANSACTIONS OF 1 ROWS \
         RETURN count(*) AS c",
    ));
    assert!(
        error.contains("of a relationship deleted by an earlier transaction"),
        "got {error:?}"
    );
}

/// The committed-deletion refusals at `OF 1 ROWS` and in the outer
/// statement (ADR-1067's second leg).
#[test]
fn writes_to_a_committed_deleted_node_refuse() {
    for (seed, statement, fragment) in committed_refusals() {
        let mut c = connection();
        c.query(seed).unwrap();
        let error = err_text(c.query(statement));
        assert!(
            error.contains(fragment),
            "{statement}: expected {fragment:?}, got {error:?}"
        );
    }
}

/// Without `IN TRANSACTIONS` both engines raise on the same shapes
/// (the finding's controls): the plain `CALL`'s per-row machinery is
/// what the interleaved path reuses, so the two spellings agree.
#[test]
fn plain_call_controls_still_refuse() {
    let mut c = connection();
    c.query(NODE_SEED).unwrap();
    for (statement, fragment) in [
        (
            "MATCH (n1:Movie) UNWIND [1, 2] AS u \
             CALL (n1) { CREATE (n1)-[:SEQUEL_OF]->(n1) DETACH DELETE n1 } \
             RETURN count(*) AS c",
            "cannot create relationship on missing node",
        ),
        (
            "UNWIND [1, 2] AS u MATCH (n:Person {name: 'Alice'}) \
             CALL (n) { SET n.name = n.name DETACH DELETE n } \
             RETURN count(*) AS c",
            "cannot access properties of a deleted node",
        ),
    ] {
        let error = err_text(c.query(statement));
        assert!(
            error.contains(fragment),
            "{statement}: expected {fragment:?}, got {error:?}"
        );
    }
}

/// The measured control keeps its agreement (ADR-1067): a constant
/// property write beside a delete, in one batch, is the lenient no-op
/// both engines keep — the body stays on the batch pass and answers
/// `c = 2`, at the default batch size and at an explicit covering one.
#[test]
fn a_constant_property_write_beside_a_delete_keeps_the_no_op() {
    for batch in ["", "OF 1000 ROWS ", "OF 100 ROWS "] {
        let mut c = connection();
        c.query("CREATE (:Movie)").unwrap();
        let result = c
            .query(&format!(
                "MATCH (n1:Movie) UNWIND [1, 2] AS u \
                 CALL (n1) {{ SET n1.released = 1 DETACH DELETE n1 }} \
                 IN TRANSACTIONS {batch}\
                 RETURN count(*) AS c"
            ))
            .unwrap();
        assert_eq!(
            first_column(&result),
            vec![Value::Int(2)],
            "batch {batch:?}"
        );
    }
}

/// The bulk shapes the pass keeps (ADR-1067's consequence): a property
/// write on an independent variable beside another variable's delete,
/// a relationship's constant write beside its delete, and the
/// scope-clause bulk delete over many nodes — none refuses, none
/// interleaves.
#[test]
fn independent_and_bulk_delete_shapes_keep_answering() {
    let mut c = connection();
    c.query("CREATE (:A {x: 0}), (:B), (:X1), (:X2)").unwrap();
    c.query(
        "MATCH (a:A), (b:B) UNWIND [1, 2] AS u \
         CALL (a, b) { SET a.x = 1 DELETE b } IN TRANSACTIONS \
         RETURN count(*) AS c",
    )
    .unwrap();
    assert_eq!(scalar(&mut c, "MATCH (n:A) RETURN n.x"), Value::Int(1));

    c.query("CREATE (:S)-[:REL {w: 0}]->(:T)").unwrap();
    let result = c
        .query(
            "MATCH ()-[r:REL]->() UNWIND [1, 2] AS u \
             CALL (r) { SET r.w = 5 DELETE r } IN TRANSACTIONS \
             RETURN count(*) AS c",
        )
        .unwrap();
    assert_eq!(first_column(&result), vec![Value::Int(2)]);

    c.query("MATCH (x:X1) CALL (x) { DETACH DELETE x } IN TRANSACTIONS OF 1 ROWS")
        .unwrap();
    assert_eq!(
        scalar(&mut c, "MATCH (n:X1) RETURN count(n)"),
        Value::Int(0)
    );
}

/// The REL8-3154 shape stays: a later batch re-deleting the entity an
/// earlier batch committed a deletion of is the silent no-op that
/// corpus pins (its reads answer the empty form), so the write
/// refusals never reach the `DELETE` targets.
#[test]
fn a_committed_deleted_node_re_delete_stays_a_no_op() {
    let mut c = connection();
    c.query("CREATE (:Movie {rating: 8.7})").unwrap();
    let result = c
        .query(
            "MATCH (n1:Movie) WITH n1 LIMIT 1 UNWIND range(1, 3) AS u \
             CALL (n1) { DETACH DELETE n1 } IN TRANSACTIONS OF 1 ROWS \
             RETURN n1.rating AS c",
        )
        .unwrap();
    assert_eq!(first_column(&result), vec![Value::Null; 3]);
}

/// The same-batch relationship variants: a `SET` whose value reads the
/// relationship an earlier row deleted refuses (the deleted read), at
/// both the default and an explicit covering batch.
#[test]
fn same_batch_relationship_reads_beside_a_delete_refuse() {
    for batch in ["OF 1000 ROWS", "OF 100 ROWS"] {
        let mut c = connection();
        c.query("CREATE (:S)-[:REL {w: 1}]->(:T)").unwrap();
        let error = err_text(c.query(&format!(
            "MATCH ()-[r:REL]->() UNWIND [1, 2] AS u \
             CALL (r) {{ SET r.w = r.w DELETE r }} IN TRANSACTIONS {batch} \
             RETURN count(*) AS c"
        )));
        assert!(
            error.contains("cannot access properties of a deleted relationship"),
            "batch {batch:?}: got {error:?}"
        );
    }
}
