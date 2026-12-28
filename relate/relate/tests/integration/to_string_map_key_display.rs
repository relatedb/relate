//! The `toString()` display form for map keys: a key renders bare when it
//! has the unquoted-identifier shape (the ADR-0182 Unicode classes the
//! lexer itself admits), and backticks every key that needs quoting. Live
//! Neo4j 2027.01.0 probe: `RETURN toString({`日本語`: 2})`
//! gives `{日本語: 2}`; `toString({`k-1`: 1, a: 2})` gives
//! `{a: 2, `k-1`: 1}` in both engines.

use crate::common;

use common::fixtures::connection;
use relate::Value;

#[test]
fn to_string_of_a_map_writes_a_unicode_identifier_key_bare() {
    let mut c = connection();
    let r = c
        .query("RETURN toString({`日本語`: 2}) AS s, toStringOrNull({`日本語`: 2}) AS sn")
        .unwrap();
    assert_eq!(
        r.rows,
        vec![vec![
            Value::String("{日本語: 2}".into()),
            Value::String("{日本語: 2}".into())
        ]]
    );
}

#[test]
fn to_string_of_a_map_still_backticks_keys_that_need_quoting() {
    let mut c = connection();
    let r = c
        .query("RETURN toString({`k-1`: 1, a: 2}) AS s, toString({`a b`: 1}) AS t")
        .unwrap();
    assert_eq!(
        r.rows,
        vec![vec![
            Value::String("{a: 2, `k-1`: 1}".into()),
            Value::String("{`a b`: 1}".into())
        ]]
    );
}

#[test]
fn a_unicode_identifier_key_also_round_trips_bare() {
    // The bare spelling the display form writes re-parses as the same key:
    // both engines accept `{日本語: 2}` unquoted, and the key reads back
    // through the dot and string-index access forms.
    let mut c = connection();
    let r = c
        .query("WITH {日本語: 2} AS m RETURN m.日本語 AS s, m['日本語'] AS t")
        .unwrap();
    assert_eq!(r.rows, vec![vec![Value::Int(2), Value::Int(2)]]);
}
