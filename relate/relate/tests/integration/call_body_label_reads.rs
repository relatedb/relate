//! The live label read a `CALL { … }` body's label write rides
//! (ADR-1042): `labels()` and a label predicate answer the store's live
//! labels after a body set them — plain and batched — the positive twin
//! of `call_in_transactions_deleted_reads.rs`'s empty-form reads.

use crate::common;

use common::fixtures::connection;
use common::rows::{row, rows, run};
use relate::Value;

/// A `CALL` body's label write is visible to `labels()` and the label
/// predicate in the same statement — plain and batched.
#[test]
fn label_reads_see_call_body_label_writes() {
    for query in [
        "MATCH (a:E {id: 1}) CALL (a) { SET a:Marked } \
         RETURN 'Marked' IN labels(a) AS marked, a:Marked AS is_marked",
        "MATCH (a:E {id: 1}) CALL (a) { SET a:Marked } IN TRANSACTIONS \
         RETURN 'Marked' IN labels(a) AS marked, a:Marked AS is_marked",
    ] {
        let mut c = connection();
        run(&mut c, "CREATE (:E {id: 1})");
        assert_eq!(
            rows(&mut c, query),
            vec![vec![Value::Bool(true), Value::Bool(true)]],
            "{query}"
        );
    }
}

/// The projected entity value itself is refreshed: `RETURN a` carries
/// the node the body relabeled, not the pre-call snapshot — the
/// write-arm refresh on the rows the materializing and batched forms
/// hand downstream.
#[test]
fn a_projected_entity_value_reflects_the_bodys_label_write() {
    for query in [
        "MATCH (a:E {id: 1}) CALL (a) { SET a:Marked } RETURN a",
        "MATCH (a:E {id: 1}) CALL (a) { SET a:Marked } IN TRANSACTIONS RETURN a",
    ] {
        let mut c = connection();
        run(&mut c, "CREATE (:E {id: 1})");
        let row = row(&mut c, query);
        let Value::Node(node) = &row[0] else {
            panic!("{query}: expected a node value, got {:?}", row[0]);
        };
        assert!(
            node.labels().iter().any(|label| label == "Marked"),
            "{query}: projected node carries {:?}",
            node.labels()
        );
    }
}
