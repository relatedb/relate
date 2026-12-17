//! REL8-1419: fold SetNodeProp / RemoveNodeProp into same-statement CreateNode in RedoLog.
//!
//! Differential & WAL replay equivalence integration test:
//! - CREATE (n:K) SET n = $m
//! - SET n += $m
//! - SET n.a = 1 SET n.a = 2 SET n.b = null
//! - CREATE (n:A) SET n:B SET n = $m (label-then-SET with uniqueness & existence constraints on :B!)
//! - CREATE (n:K) SET n = $m followed by REMOVE n.a
//! - multi-node CREATE (a:K), (b:K) SET a = $m1, b = $m2
//! - explicit transaction CREATE (n:K) in stmt 1 + SET n = $m in stmt 2 (with constraint violation in stmt 2!)
//! - CALL { ... } IN TRANSACTIONS with ON ERROR CONTINUE rollback
//!
//! Persist to a temp WAL store, reopen from WAL, verify exact node labels, properties, and
//! index lookup results survive WAL replay identically!

use crate::common::{
    rows::rows,
    values::{int, map, params, string},
};
use relate::{Database, Value};

#[test]
fn fold_set_and_remove_node_prop_into_create_node_wal_replay_equivalence() {
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap();

    // 1. Initial run on fresh DB
    {
        let db = Database::open(uri).unwrap();
        let mut conn = db.connect().unwrap();

        // Setup schema constraints for testing:
        // Existence & Uniqueness on :B(key), and existence on :B(val)
        conn.query("CREATE CONSTRAINT unique_b_key FOR (n:B) REQUIRE n.key IS UNIQUE")
            .unwrap();
        conn.query("CREATE CONSTRAINT exist_b_val FOR (n:B) REQUIRE n.val IS NOT NULL")
            .unwrap();

        // Uniqueness on :K7(code) for explicit transaction test
        conn.query("CREATE CONSTRAINT unique_k7_code FOR (n:K7) REQUIRE n.code IS UNIQUE")
            .unwrap();

        // Uniqueness on :K8(key) for IN TRANSACTIONS test
        conn.query("CREATE CONSTRAINT unique_k8_key FOR (n:K8) REQUIRE n.key IS UNIQUE")
            .unwrap();

        // Case 1: CREATE (n:K) SET n = $m
        conn.query_with_params(
            "CREATE (n:K1) SET n = $m",
            params(&[("m", map(&[("x", int(10)), ("y", string("foo"))]))]),
        )
        .unwrap();

        // Case 2: SET n += $m
        conn.query_with_params(
            "CREATE (n:K2 {p: 1, q: 2}) SET n += $m",
            params(&[("m", map(&[("q", int(99)), ("r", int(100))]))]),
        )
        .unwrap();

        // Case 3: SET n.a = 1 SET n.a = 2 SET n.b = null
        conn.query("CREATE (n:K3 {a: 0, b: 'temp'}) SET n.a = 1 SET n.a = 2 SET n.b = null")
            .unwrap();

        // Case 4: CREATE (n:A) SET n:B SET n = $m
        // (label-then-SET with uniqueness & existence constraints on :B!)
        conn.query_with_params(
            "CREATE (n:A) SET n:B SET n = $m",
            params(&[("m", map(&[("key", string("b1")), ("val", int(42))]))]),
        )
        .unwrap();

        // Verify constraint violation fails correctly:
        // Trying to create another :B with duplicate key "b1"
        let dup_err = conn.query_with_params(
            "CREATE (n:A) SET n:B SET n = $m",
            params(&[("m", map(&[("key", string("b1")), ("val", int(43))]))]),
        );
        assert!(dup_err.is_err(), "duplicate key on :B must fail constraint");

        // Trying to create :B without required 'val' property
        let exist_err = conn.query_with_params(
            "CREATE (n:A) SET n:B SET n = $m",
            params(&[("m", map(&[("key", string("b2"))]))]),
        );
        assert!(
            exist_err.is_err(),
            "missing val on :B must fail existence constraint"
        );

        // Case 5: CREATE (n:K) SET n = $m followed by REMOVE n.a
        conn.query_with_params(
            "CREATE (n:K5) SET n = $m WITH n REMOVE n.a",
            params(&[("m", map(&[("a", int(1)), ("b", int(2))]))]),
        )
        .unwrap();

        // Case 6: multi-node CREATE (a:K), (b:K) SET a = $m1, b = $m2
        conn.query_with_params(
            "CREATE (a:K6), (b:K6) SET a = $m1, b = $m2",
            params(&[
                ("m1", map(&[("id", int(1)), ("name", string("alpha"))])),
                ("m2", map(&[("id", int(2)), ("name", string("beta"))])),
            ]),
        )
        .unwrap();

        // Case 7: explicit transaction CREATE (n:K) in stmt 1 + SET n = $m in stmt 2
        // (with constraint violation in stmt 2!)
        // Seed an existing node with code: "dup"
        conn.query("CREATE (:K7 {code: 'dup'})").unwrap();

        conn.begin().unwrap();
        conn.query("CREATE (n:K7 {id: 100}) RETURN n").unwrap();
        let stmt2_err = conn.query_with_params(
            "MATCH (n:K7 {id: 100}) SET n = $m",
            params(&[("m", map(&[("id", int(100)), ("code", string("dup"))]))]),
        );
        assert!(
            stmt2_err.is_err(),
            "stmt 2 constraint violation should fail"
        );
        conn.rollback().unwrap();

        // Verify node with id: 100 does not exist after rollback
        let r_k7 = rows(&mut conn, "MATCH (n:K7 {id: 100}) RETURN count(n)");
        assert_eq!(r_k7, vec![vec![int(0)]]);

        // Case 8: CALL { ... } IN TRANSACTIONS with ON ERROR CONTINUE rollback
        conn.query("CREATE (:K8 {key: 'existing'})").unwrap();
        conn.query(
            "UNWIND [{key: 'batch1'}, {key: 'existing'}, {key: 'batch2'}] AS r \
             CALL { WITH r CREATE (n:K8) SET n = r } IN TRANSACTIONS OF 1 ROWS ON ERROR CONTINUE",
        )
        .unwrap();

        // Verify batch1 and batch2 committed, but existing was not duplicated
        let r_k8 = rows(&mut conn, "MATCH (n:K8) RETURN n.key ORDER BY n.key");
        assert_eq!(
            r_k8,
            vec![
                vec![string("batch1")],
                vec![string("batch2")],
                vec![string("existing")],
            ]
        );
    }

    // 2. Reopen from WAL without checkpointing!
    // Verify exact node labels, properties, and index lookup results survive WAL replay identically!
    {
        let db = Database::open(uri).unwrap();
        let mut conn = db.connect().unwrap();

        // Verify Case 1: K1
        assert_eq!(
            rows(&mut conn, "MATCH (n:K1) RETURN n.x, n.y"),
            vec![vec![int(10), string("foo")]],
        );

        // Verify Case 2: K2
        assert_eq!(
            rows(&mut conn, "MATCH (n:K2) RETURN n.p, n.q, n.r"),
            vec![vec![int(1), int(99), int(100)]],
        );

        // Verify Case 3: K3
        assert_eq!(
            rows(&mut conn, "MATCH (n:K3) RETURN n.a, n.b"),
            vec![vec![int(2), Value::Null]],
        );

        // Verify Case 4: A:B and index lookup
        assert_eq!(
            rows(&mut conn, "MATCH (n:B) RETURN n:A, n:B, n.key, n.val"),
            vec![vec![
                Value::Bool(true),
                Value::Bool(true),
                string("b1"),
                int(42),
            ]],
        );
        // Index seek on :B(key)
        assert_eq!(
            rows(&mut conn, "MATCH (n:B {key: 'b1'}) RETURN n.val"),
            vec![vec![int(42)]],
        );

        // Verify Case 5: K5 (removed property)
        assert_eq!(
            rows(&mut conn, "MATCH (n:K5) RETURN n.a, n.b"),
            vec![vec![Value::Null, int(2)]],
        );

        // Verify Case 6: K6
        assert_eq!(
            rows(&mut conn, "MATCH (n:K6) RETURN n.id, n.name ORDER BY n.id"),
            vec![vec![int(1), string("alpha")], vec![int(2), string("beta")],],
        );

        // Verify Case 7: K7 (rolled back id: 100 remains absent, only 'dup' exists)
        assert_eq!(
            rows(&mut conn, "MATCH (n:K7) RETURN n.code"),
            vec![vec![string("dup")]],
        );

        // Verify Case 8: K8
        assert_eq!(
            rows(&mut conn, "MATCH (n:K8) RETURN n.key ORDER BY n.key"),
            vec![
                vec![string("batch1")],
                vec![string("batch2")],
                vec![string("existing")],
            ],
        );
        // Index seek on :K8(key)
        assert_eq!(
            rows(&mut conn, "MATCH (n:K8 {key: 'batch1'}) RETURN n.key"),
            vec![vec![string("batch1")]],
        );
    }
}
