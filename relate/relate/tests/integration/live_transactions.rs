//! Multi-connection and live transaction registry tests (ADR-0948).

use std::collections::BTreeMap;

use relate::Value;

use crate::common;

use common::fixtures::connection;
use common::rows::{run, run_with_params};

#[test]
fn cross_connection_open_explicit_transaction_visibility() {
    let db = relate::Database::open(":memory:").expect("open db");
    let mut conn_a = db.connect().expect("connect a");
    let mut conn_b = db.connect().expect("connect b");

    conn_a.begin().expect("begin explicit txn");
    run(&mut conn_a, "CALL tx.setMetaData({job: 'import', step: 1})");

    let res = run(&mut conn_b, "SHOW TRANSACTIONS YIELD *");
    assert_eq!(res.rows.len(), 2);

    let rows: Vec<BTreeMap<String, Value>> = (0..res.rows.len())
        .map(|i| {
            res.header
                .columns
                .iter()
                .cloned()
                .zip(res.rows[i].iter().cloned())
                .collect()
        })
        .collect();

    let a_row = rows
        .iter()
        .find(|r| r.get("currentQuery") == Some(&Value::Null))
        .expect("found idle explicit txn");
    assert_eq!(a_row.get("database"), Some(&Value::String("neo4j".into())));
    assert_eq!(a_row.get("status"), Some(&Value::String("Running".into())));
    assert_eq!(
        a_row.get("protocol"),
        Some(&Value::String("embedded".into()))
    );
    assert!(matches!(
        a_row.get("startTime"),
        Some(Value::Temporal(t)) if matches!(**t, relate::Temporal::DateTime { .. })
    ));
    assert!(matches!(
        a_row.get("elapsedTime"),
        Some(Value::Temporal(t)) if matches!(**t, relate::Temporal::Duration { .. })
    ));
    assert_eq!(
        a_row.get("metaData"),
        Some(&Value::map(BTreeMap::from([
            ("job".to_string(), Value::String("import".into())),
            ("step".to_string(), Value::Int(1)),
        ])))
    );
    assert_eq!(a_row.get("currentQueryId"), Some(&Value::Null));

    let b_row = rows
        .iter()
        .find(|r| r.get("currentQuery") == Some(&Value::String("SHOW TRANSACTIONS YIELD *".into())))
        .expect("found b's query");
    assert!(matches!(
        b_row.get("currentQueryId"),
        Some(Value::String(s)) if s.starts_with("query-")
    ));
    assert!(matches!(
        b_row.get("currentQueryProgress"),
        Some(Value::Map(_))
    ));

    conn_a.commit().expect("commit a");
    let res_after = run(&mut conn_b, "SHOW TRANSACTIONS YIELD *");
    assert_eq!(res_after.rows.len(), 1);
}

#[test]
fn cross_connection_active_running_query_visibility() {
    let db = relate::Database::open(":memory:").expect("open db");
    let mut conn_a = db.connect().expect("connect a");
    let mut conn_b = db.connect().expect("connect b");

    let handle = std::thread::spawn(move || {
        let params = BTreeMap::from([("p".to_string(), Value::Int(42))]);
        run_with_params(
            &mut conn_a,
            "UNWIND range(1, 8000000) AS x WITH count(x) AS c, $p AS p RETURN c + p",
            params,
        )
    });

    let mut observed_a = false;
    for _ in 0..500 {
        let res = run(&mut conn_b, "SHOW TRANSACTIONS YIELD *");
        let rows: Vec<BTreeMap<String, Value>> = (0..res.rows.len())
            .map(|i| {
                res.header
                    .columns
                    .iter()
                    .cloned()
                    .zip(res.rows[i].iter().cloned())
                    .collect()
            })
            .collect();
        if let Some(row) = rows.iter().find(|r| {
            matches!(
                r.get("currentQuery"),
                Some(Value::String(s)) if s.contains("range(1, 8000000)")
            )
        }) {
            observed_a = true;
            assert_eq!(
                row.get("currentQueryStatus"),
                Some(&Value::String("running".into()))
            );
            assert!(matches!(
                row.get("currentQueryId"),
                Some(Value::String(s)) if s.starts_with("query-")
            ));
            assert_eq!(
                row.get("parameters"),
                Some(&Value::map(BTreeMap::from([(
                    "p".to_string(),
                    Value::Int(42)
                )])))
            );
            assert!(matches!(
                row.get("currentQueryStartTime"),
                Some(Value::Temporal(t)) if matches!(**t, relate::Temporal::DateTime { .. })
            ));
            assert!(matches!(
                row.get("currentQueryElapsedTime"),
                Some(Value::Temporal(t)) if matches!(**t, relate::Temporal::Duration { .. })
            ));
            assert!(matches!(
                row.get("currentQueryProgress"),
                Some(Value::Map(m)) if m.len() == 11
            ));
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(
        observed_a,
        "observed A's running query in SHOW TRANSACTIONS"
    );
    let _ = handle.join().expect("join a");
}

#[test]
fn cross_connection_terminate_cancels_running_query() {
    let db = relate::Database::open(":memory:").expect("open db");
    let mut conn_a = db.connect().expect("connect a");
    let mut conn_b = db.connect().expect("connect b");

    let handle = std::thread::spawn(move || {
        conn_a.execute("UNWIND range(1, 50000000) AS x RETURN count(x)")
    });

    let mut target_id = None;
    for _ in 0..500 {
        let res = run(&mut conn_b, "SHOW TRANSACTIONS YIELD *");
        let rows: Vec<BTreeMap<String, Value>> = (0..res.rows.len())
            .map(|i| {
                res.header
                    .columns
                    .iter()
                    .cloned()
                    .zip(res.rows[i].iter().cloned())
                    .collect()
            })
            .collect();
        if let Some(row) = rows.iter().find(|r| {
            matches!(
                r.get("currentQuery"),
                Some(Value::String(s)) if s.contains("range(1, 50000000)")
            )
        }) {
            if let Some(Value::String(id)) = row.get("transactionId") {
                target_id = Some(id.to_string());
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }

    let txn_id = target_id.expect("found target transaction id");
    let term_query = format!(
        "TERMINATE TRANSACTIONS '{txn_id}' YIELD transactionId, username, message RETURN transactionId, username, message"
    );
    let term_res = run(&mut conn_b, &term_query);
    assert_eq!(term_res.rows.len(), 1);
    assert_eq!(
        term_res.rows[0],
        vec![
            Value::String(txn_id.into()),
            Value::String("".into()),
            Value::String("Transaction terminated.".into()),
        ]
    );

    let a_res = handle.join().expect("join a");
    assert!(matches!(a_res, Err(relate::Error::Cancelled)));
}

#[test]
fn cross_connection_terminate_idle_explicit_transaction() {
    let db = relate::Database::open(":memory:").expect("open db");
    let mut conn_a = db.connect().expect("connect a");
    let mut conn_b = db.connect().expect("connect b");

    conn_a.begin().expect("begin a");
    run(&mut conn_a, "CREATE (:NodeA)");

    let res = run(
        &mut conn_b,
        "SHOW TRANSACTIONS YIELD transactionId, currentQuery WHERE currentQuery IS NULL RETURN transactionId",
    );
    assert_eq!(res.rows.len(), 1);
    let a_txn_id = match &res.rows[0][0] {
        Value::String(s) => s.to_string(),
        other => panic!("expected string transaction id, got {other:?}"),
    };

    let term_query = format!("TERMINATE TRANSACTIONS '{a_txn_id}'");
    let term_res = run(&mut conn_b, &term_query);
    assert_eq!(term_res.rows.len(), 1);
    assert_eq!(
        term_res.rows[0][2],
        Value::String("Transaction terminated.".into())
    );

    let next_res = conn_a.execute("CREATE (:NodeB)");
    assert!(matches!(next_res, Err(relate::Error::Cancelled)));

    let commit_res = conn_a.commit();
    assert!(matches!(commit_res, Err(relate::Error::Cancelled)));

    conn_a.rollback().expect("rollback succeeds");

    let after_res = run(
        &mut conn_b,
        "SHOW TRANSACTIONS YIELD transactionId, currentQuery WHERE currentQuery IS NULL RETURN transactionId",
    );
    assert!(after_res.rows.is_empty());
}

#[test]
fn self_termination_autocommit_and_explicit() {
    let db = relate::Database::open(":memory:").expect("open db");
    let mut conn = db.connect().expect("connect");

    let res = run(
        &mut conn,
        "SHOW TRANSACTIONS YIELD transactionId AS id WITH id TERMINATE TRANSACTIONS id YIELD transactionId, message RETURN transactionId, message",
    );
    assert_eq!(res.rows.len(), 1);
    assert_eq!(
        res.rows[0][1],
        Value::String("Transaction terminated.".into())
    );

    conn.begin().expect("begin explicit");
    let res_id = run(
        &mut conn,
        "SHOW TRANSACTIONS YIELD transactionId RETURN transactionId",
    );
    assert_eq!(res_id.rows.len(), 1);
    let own_id = match &res_id.rows[0][0] {
        Value::String(s) => s.to_string(),
        other => panic!("expected string transaction id, got {other:?}"),
    };

    let term_res = run(
        &mut conn,
        &format!("TERMINATE TRANSACTIONS '{own_id}' YIELD message RETURN message"),
    );
    assert_eq!(term_res.rows.len(), 1);
    assert_eq!(
        term_res.rows[0][0],
        Value::String("Transaction terminated.".into())
    );

    let next_stmt = conn.execute("RETURN 1");
    assert!(matches!(next_stmt, Err(relate::Error::Cancelled)));

    let commit_res = conn.commit();
    assert!(matches!(commit_res, Err(relate::Error::Cancelled)));

    conn.rollback().expect("rollback cleans up");
}

#[test]
fn current_query_progress_11_key_map() {
    let mut conn = connection();
    let res = run(
        &mut conn,
        "SHOW TRANSACTIONS YIELD currentQueryProgress RETURN currentQueryProgress",
    );
    assert_eq!(res.rows.len(), 1);
    let map = match &res.rows[0][0] {
        Value::Map(m) => m,
        other => panic!("expected map, got {other:?}"),
    };
    assert_eq!(map.len(), 11);
    let expected_keys = [
        "fileLinesRead",
        "labelsAdded",
        "labelsRemoved",
        "nodesCreated",
        "nodesDeleted",
        "propertiesSet",
        "relationshipsCreated",
        "relationshipsDeleted",
        "transactionsCommitted",
        "transactionsRolledBack",
        "transactionsStarted",
    ];
    for key in expected_keys {
        assert!(
            matches!(map.get(key), Some(Value::Int(_))),
            "missing or non-int key {key}"
        );
    }
}
