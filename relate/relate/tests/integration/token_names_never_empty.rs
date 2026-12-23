//! ADR-1027: a label, relationship type or property key is never empty or
//! null-byte-bearing. A name written in the query text is refused at the
//! parser at the name's position, a key that arrives as a bound map's entry
//! is refused by the one property-admission walk, and neither refusal
//! reaches recovery: a store that already holds an empty token opens and
//! stays readable.

use crate::common;

use std::collections::BTreeMap;
use std::sync::Arc;

use relate::{Connection, Database, RedoOp, Value};

use common::fixtures::connection;
use common::rows::{assert_rejected, assert_rejected_with_params, assert_syntax_error, rows, run};
use common::values::{int, map, params, string};

const REFUSAL: &str =
    "'' is not a valid token name. Token names cannot be empty or contain any null-bytes.";

/// Every spelling of an empty name in the query text, one per grammar
/// position that reads a label, relationship type or property key —
/// reads included, as Neo4j refuses them.
const TEXT_SPELLINGS: &[&str] = &[
    "CREATE (:``)",
    "CREATE (:A:``)",
    "CREATE ()-[:``]->()",
    "CREATE ({``: 1})",
    "CREATE ({'': 1})",
    "CREATE (n) SET n:``",
    "CREATE (n) SET n.`` = 1",
    "CREATE (n) REMOVE n:``",
    "CREATE (n {a: 1}) REMOVE n.``",
    "MERGE (:``)",
    "MERGE ({``: 1})",
    "MATCH (n:``) RETURN n",
    "MATCH (n:A|``) RETURN n",
    "MATCH (n) WHERE PROPERTY_EXISTS(n, ``) RETURN n",
    "MATCH (n:A) USING INDEX n:A(``) WHERE n.x = 1 RETURN n",
    "MATCH ()-[r:``]->() RETURN r",
    "MATCH (n {``: 1}) RETURN n",
    "MATCH (n) WHERE n.`` = 1 RETURN n",
    "MATCH (n) RETURN n.``",
    "MATCH (n) RETURN n ORDER BY n.``",
    "MATCH (n) RETURN n {.``}",
    "CREATE INDEX FOR (n:``) ON (n.x)",
    "CREATE INDEX FOR (n:A) ON (n.``)",
];

/// Run `check` over a connection to a fresh Native directory store.
fn on_a_native_store(check: fn(&mut Connection)) {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(relate_test_support::uri(dir.path())).unwrap();
    check(&mut db.connect().unwrap());
}

/// The refusal matrix over one connection: each text spelling is a
/// `SyntaxError` at the name, and the statement did not run.
fn assert_text_spellings_refused(conn: &mut Connection) {
    for statement in TEXT_SPELLINGS {
        let error = assert_rejected(conn, statement, REFUSAL);
        assert!(
            error.to_string().contains("42I11"),
            "{statement}: the status is named, got: {error}"
        );
        assert_syntax_error(&error);
    }
    assert_eq!(rows(conn, "MATCH (n) RETURN count(n)")[0][0], int(0));
}

/// A key that arrives as a value is refused by the admission walk: the map
/// parameter and the map expression, for `SET =`, `SET +=` and a pattern's
/// whole-map parameter.
fn assert_bound_map_keys_refused(conn: &mut Connection) {
    let bad = params(&[("m", map(&[("", int(1))]))]);
    for statement in [
        "CREATE (n) SET n += $m",
        "CREATE (n) SET n = $m",
        "CREATE (n $m)",
        "CREATE (n) SET n += {``: 1}",
        "CREATE (n) SET n = {``: 1}",
        "UNWIND [$m] AS x CREATE (n) SET n += x",
    ] {
        let error = assert_rejected_with_params(conn, statement, bad.clone(), REFUSAL);
        assert_syntax_error(&error);
    }
    // A later key is as refused as the first, and a valid sibling is not
    // written beside it.
    let mixed = params(&[("m", map(&[("a", int(1)), ("", int(2))]))]);
    assert_rejected_with_params(conn, "CREATE (n) SET n += $m", mixed, REFUSAL);
    assert_eq!(rows(conn, "MATCH (n) RETURN count(n)")[0][0], int(0));
}

/// The names Neo4j does not refuse because no token is made: a map literal
/// key, an alias, a variable, `keys()` over a map and a dynamic read.
fn assert_non_token_positions_accepted(conn: &mut Connection) {
    assert_eq!(
        rows(conn, "RETURN {``: 1} AS m")[0][0],
        map(&[("", int(1))])
    );
    assert_eq!(rows(conn, "RETURN 1 AS ``")[0][0], int(1));
    assert_eq!(rows(conn, "WITH 1 AS `` RETURN ``")[0][0], int(1));
    assert_eq!(
        rows(conn, "RETURN keys({``: 1}) AS k")[0][0],
        Value::List(vec![string("")].into())
    );
    let by_key = conn
        .query_with_params("RETURN {``: 1}[$k] AS v", params(&[("k", string(""))]))
        .unwrap();
    assert_eq!(by_key.rows[0][0], int(1), "a map read by an empty key");
    let read = conn
        .query_with_params(
            "CREATE (n {a: 1}) RETURN n[$k] AS v",
            params(&[("k", string(""))]),
        )
        .unwrap();
    assert_eq!(
        read.rows[0][0],
        Value::Null,
        "an empty dynamic read is a null read"
    );
    // The valid neighbours of every refused form still run.
    run(conn, "CREATE (:A {b: 1})-[:R {c: 2}]->(:B)");
    run(conn, "MATCH (n:A) SET n:C, n.d = 3 REMOVE n:C");
}

#[test]
fn an_empty_name_in_the_text_is_refused_in_memory() {
    assert_text_spellings_refused(&mut connection());
}

#[test]
fn an_empty_name_in_the_text_is_refused_on_a_native_store() {
    on_a_native_store(assert_text_spellings_refused);
}

#[test]
fn an_empty_key_in_a_bound_map_is_refused_in_memory() {
    assert_bound_map_keys_refused(&mut connection());
}

#[test]
fn an_empty_key_in_a_bound_map_is_refused_on_a_native_store() {
    on_a_native_store(assert_bound_map_keys_refused);
}

#[test]
fn a_null_byte_key_is_refused_like_an_empty_one() {
    let mut conn = connection();
    let nul = "a\0b";
    let error = conn
        .query_with_params(
            "CREATE (n) SET n += $m",
            params(&[("m", map(&[(nul, int(1))]))]),
        )
        .unwrap_err();
    assert!(
        error.to_string().contains("is not a valid token name"),
        "{error}"
    );
    assert_syntax_error(&error);
    // A backticked name carrying a NUL is refused at the parser too.
    let statement = format!("CREATE (:`{nul}`)");
    let error = conn.query(&statement).unwrap_err();
    assert!(error.to_string().contains("42I11"), "{error}");
}

#[test]
fn the_names_that_make_no_token_stay_accepted_in_memory() {
    assert_non_token_positions_accepted(&mut connection());
}

#[test]
fn the_names_that_make_no_token_stay_accepted_on_a_native_store() {
    on_a_native_store(assert_non_token_positions_accepted);
}

/// The dynamic positions keep their own 42I11 text — no existing message
/// changes.
#[test]
fn the_dynamic_positions_keep_their_authored_text() {
    let mut conn = connection();
    run(&mut conn, "CREATE (:A)");
    let error = conn
        .query_with_params("MATCH (n:A) SET n:$($l)", params(&[("l", string(""))]))
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("A label name cannot be empty or contain any null-bytes"),
        "{error}"
    );
}

/// A store that already holds an empty token — written before the rule —
/// opens from its WAL and from its checkpoint, and its data stays reachable
/// through the forms that name no token.
#[test]
fn a_store_holding_an_empty_token_still_opens_and_reads() {
    let dir = tempfile::tempdir().unwrap();
    let uri = relate_test_support::uri(dir.path());
    {
        let db = Database::open(uri).unwrap();
        // A replicated record applies unchecked: its source admitted it.
        db.apply_replicated(
            1,
            vec![RedoOp::CreateNode {
                id: 1,
                labels: Arc::new(vec!["".into()]),
                properties: relate_core::PropertyMap::share(BTreeMap::from([(
                    String::new(),
                    relate_core::Value::Int(7),
                )])),
            }],
        )
        .unwrap();
    }
    let read = |db: &Database| {
        let mut conn = db.connect().unwrap();
        let by_key = conn
            .query_with_params(
                "MATCH (n) RETURN n[$k] AS v, labels(n) AS l, keys(n) AS ks",
                params(&[("k", string(""))]),
            )
            .unwrap();
        assert_eq!(by_key.rows.len(), 1);
        assert_eq!(by_key.rows[0][0], int(7));
        assert_eq!(by_key.rows[0][1], Value::List(vec![string("")].into()));
        assert_eq!(by_key.rows[0][2], Value::List(vec![string("")].into()));
    };
    // Replay from the WAL.
    let db = Database::open(uri).unwrap();
    read(&db);
    // And from a checkpoint.
    db.checkpoint().unwrap();
    drop(db);
    read(&Database::open(uri).unwrap());
}
