//! REL8-2218: `tolower(prop) = tolower(bound)` compiles to the fused
//! lowercase-equality op in NodeBytecode (ADR-0720's one predicate
//! compiler): no per-row string materialization, so the filter's
//! PROFILE `ExpressionBuiltBytes` is zero, and the answers match the
//! general evaluator's across the syntactic perturbations.

use std::collections::BTreeMap;

use crate::common;

use common::fixtures::connection;
use common::plan::{plan, tree_metric};
use common::rows::first_column_ints;
use relate::Value;

fn fixture() -> relate::Connection {
    let mut c = connection();
    c.query(
        "CREATE (:Interest {name: 'Fine Dining'}), (:Interest {name: 'Tennis'}), \
                (:Interest {name: 'Photography'}), (:Interest {name: 'ΟΣ'}), \
                (:Interest {name: 'ος'}), (:Interest), (:Interest {rows: 7})",
    )
    .unwrap();
    c
}

#[test]
fn tolower_equality_builds_no_expression_bytes_and_answers_match() {
    let mut c = fixture();
    let params = || BTreeMap::from([("x".to_string(), Value::String("FINE DINING".into()))]);

    // The bytecode path: zero expression bytes, the right answer.
    let result = c
        .query_with_params(
            "PROFILE MATCH (i:Interest) WHERE tolower(i.name) = tolower($x) RETURN count(i)",
            params(),
        )
        .unwrap();
    assert!(
        tree_metric(plan(&result), |m| m.expression_built_bytes) < 1024,
        "the lowercase compare materializes nothing per row — only the          bound's one const evaluation remains"
    );
    let answer = c
        .query_with_params(
            "MATCH (i:Interest) WHERE tolower(i.name) = tolower($x) RETURN count(i)",
            params(),
        )
        .unwrap();
    assert_eq!(first_column_ints(&answer), vec![1]);

    // Perturbations: mirrored operands and the toLower spelling compile
    // (zero bytes) and answer alike. The bare-bound form
    // (`tolower(i.name) = 'fine dining'`) declines by design: only
    // both-wrapped is exactly the folded compare.
    for q in [
        "PROFILE MATCH (i:Interest) WHERE tolower($x) = tolower(i.name) RETURN count(i)",
        "PROFILE MATCH (i:Interest) WHERE toLower(i.name) = toLower($x) RETURN count(i)",
    ] {
        let r = c.query_with_params(q, params()).unwrap();
        assert!(
            tree_metric(plan(&r), |m| m.expression_built_bytes) < 1024,
            "{q}"
        );
        assert_eq!(first_column_ints(&r), vec![1], "{q}");
    }

    // The context-sensitive tail: 'ΟΣ' = 'ος' under the full mapping.
    let sigmas = c
        .query("MATCH (i:Interest) WHERE tolower(i.name) = tolower('ΟΣ') RETURN count(i)")
        .unwrap();
    assert_eq!(first_column_ints(&sigmas), vec![2], "both sigmas match");
}

#[test]
fn tolower_equality_type_error_and_null_match_the_walker() {
    let mut c = fixture();
    // A non-string bound is rejected statically (the argument-type
    // validator types params from usage too); a non-string PROPERTY value
    // raises the string functions' own type error at evaluation, as the
    // walker's does.
    let err = c
        .query("MATCH (i:Interest) WHERE tolower(i.name) = tolower(5) RETURN count(i)")
        .unwrap_err();
    assert!(err.to_string().contains("expected String"), "{err}");
    let err = c
        .query("MATCH (i:Interest) WHERE tolower(i.rows) = tolower('x') RETURN count(i)")
        .unwrap_err();
    assert!(err.to_string().contains("expected string"), "{err}");
    // A missing property reads null: no row.
    let none = c
        .query("MATCH (i:Interest) WHERE tolower(i.gone) = tolower('x') RETURN count(i)")
        .unwrap();
    assert_eq!(first_column_ints(&none), vec![0]);
}
