//! The type an id column is stored and matched as: `{id-type:...}` on the
//! node header, and relationship endpoints that follow their id group
//! (ADR-1045).

use relate::Value;
use relate_import::{run, IdType, ImportError, OnError, Options};

use crate::support::*;

fn import(dir: &std::path::Path, nodes: &[(&str, &str)], rels: &[(&str, &str)]) -> Options {
    let group = |files: &[(&str, &str)], prefix: &str| -> Vec<String> {
        files
            .iter()
            .enumerate()
            .map(|(i, (tag, body))| {
                format!("{tag}={}", write(dir, &format!("{prefix}{i}.csv"), body))
            })
            .collect()
    };
    opts(&dir.join("store"), &group(nodes, "n"), &group(rels, "r"))
}

fn validation_message(err: ImportError) -> String {
    match err {
        ImportError::Validation { message, .. } => message,
        other => panic!("expected a validation error, got {other}"),
    }
}

#[test]
fn an_id_declared_as_a_string_keeps_its_text_and_its_relationships() {
    let dir = tempfile::tempdir().unwrap();
    let report = run(&import(
        dir.path(),
        &[(
            "Part",
            "code:ID(Part){id-type:string},name\n007,bolt\n7,nut\n",
        )],
        &[("FITS", ":START_ID(Part),:END_ID(Part)\n007,7\n")],
    ))
    .unwrap();
    assert_eq!(report.rejected_total, 0);
    let db = open_store(&dir.path().join("store"));
    assert_eq!(count(&db, "MATCH (n:Part) RETURN count(n)"), 2);
    assert_eq!(
        text(
            &db,
            "MATCH (:Part {code: '007'})-[:FITS]->(n:Part) RETURN n.code"
        ),
        "7"
    );
}

#[test]
fn an_undeclared_id_column_of_digits_is_still_an_int() {
    let dir = tempfile::tempdir().unwrap();
    run(&import(
        dir.path(),
        &[("P", "code:ID(P),name\n0123,A\n")],
        &[],
    ))
    .unwrap();
    let db = open_store(&dir.path().join("store"));
    assert_eq!(scalar(&db, "MATCH (n:P) RETURN n.code"), Value::Int(123));
}

#[test]
fn a_declared_int_reads_a_column_the_sample_would_make_a_string() {
    let dir = tempfile::tempdir().unwrap();
    let err = run(&import(
        dir.path(),
        &[("P", "id:ID(P){id-type:int}\n1\nx\n")],
        &[],
    ))
    .unwrap_err();
    assert!(validation_message(err).contains("not a valid int"));
}

#[test]
fn endpoints_take_the_type_of_their_group_when_a_file_mixes_digits_and_text() {
    let dir = tempfile::tempdir().unwrap();
    let report = run(&import(
        dir.path(),
        &[("P", "code:ID(P)\n007\nx1\n")],
        &[("K", ":START_ID(P),:END_ID(P)\n007,007\n")],
    ))
    .unwrap();
    assert_eq!(report.rejected_total, 0);
    let db = open_store(&dir.path().join("store"));
    assert_eq!(count(&db, "MATCH ()-[r:K]->() RETURN count(r)"), 1);
}

#[test]
fn one_bad_endpoint_rejects_its_own_row_only() {
    let dir = tempfile::tempdir().unwrap();
    let mut o = import(
        dir.path(),
        &[("P", "id:ID(P)\n1\n2\n3\n")],
        &[("K", ":START_ID(P),:END_ID(P)\n1,2\n2,3\n3,oops\n")],
    );
    o.on_error = OnError::Skip;
    let report = run(&o).unwrap();
    assert_eq!(report.rejected_total, 1);
    let db = open_store(&dir.path().join("store"));
    assert_eq!(count(&db, "MATCH ()-[r:K]->() RETURN count(r)"), 2);
}

#[test]
fn a_float_endpoint_against_an_int_group_rejects_the_row_under_skip() {
    let dir = tempfile::tempdir().unwrap();
    let mut o = import(
        dir.path(),
        &[("P", "id:ID(P)\n1\n2\n")],
        &[("K", ":START_ID(P),:END_ID(P)\n1,2\n2,1.5\n")],
    );
    o.on_error = OnError::Skip;
    let report = run(&o).unwrap();
    assert_eq!(report.rejected_total, 1);
    let db = open_store(&dir.path().join("store"));
    assert_eq!(count(&db, "MATCH ()-[r:K]->() RETURN count(r)"), 1);
}

#[test]
fn a_group_with_undeclared_ids_of_both_types_still_detects_endpoints() {
    let dir = tempfile::tempdir().unwrap();
    let report = run(&import(
        dir.path(),
        &[("P", "id:ID(P)\n1\n2\n"), ("P", "id:ID(P)\na\nb\n")],
        &[("K", ":START_ID(P),:END_ID(P)\n1,2\n")],
    ))
    .unwrap();
    assert_eq!(report.rejected_total, 0);
}

#[test]
fn a_declared_type_that_conflicts_with_another_file_of_the_group_is_an_error() {
    for (first, second) in [
        ("id:ID(P){id-type:string}\n1\n", "id:ID(P)\n2\n"),
        ("id:ID(P)\n2\n", "id:ID(P){id-type:string}\n1\n"),
        (
            "id:ID(P){id-type:int}\n2\n",
            "id:ID(P){id-type:string}\n1\n",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let err = run(&import(dir.path(), &[("P", first), ("P", second)], &[])).unwrap_err();
        let message = validation_message(err);
        assert!(
            message.contains("id group 'P'") && message.contains("{id-type:"),
            "{message}"
        );
    }
}

#[test]
fn a_declared_type_agreeing_across_files_is_accepted() {
    let dir = tempfile::tempdir().unwrap();
    run(&import(
        dir.path(),
        &[
            ("P", "id:ID(P){id-type:string}\n1\n"),
            ("P", "id:ID(P){id-type:string}\n2\n"),
        ],
        &[("K", ":START_ID(P),:END_ID(P)\n1,2\n")],
    ))
    .unwrap();
}

#[test]
fn a_bad_id_option_is_a_header_error_naming_the_cell() {
    for (cell, needle) in [
        ("c:ID(P){id-type:float}", "'float' is not an id type"),
        ("c:ID(P){label:Q}", "unknown id option 'label'"),
        ("c:ID(P){}", "not key:value"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let err = run(&import(dir.path(), &[("P", &format!("{cell}\n1\n"))], &[])).unwrap_err();
        let message = validation_message(err);
        assert!(
            message.contains(needle) && message.contains(cell),
            "{message}"
        );
    }
}

#[test]
fn an_endpoint_takes_no_options() {
    let dir = tempfile::tempdir().unwrap();
    let err = run(&import(
        dir.path(),
        &[("P", "id:ID(P)\n1\n")],
        &[("K", ":START_ID(P){id-type:string},:END_ID(P)\n1,1\n")],
    ))
    .unwrap_err();
    assert!(validation_message(err).contains("only ID takes options"));
}

#[test]
fn the_report_schema_shows_the_declared_type() {
    let dir = tempfile::tempdir().unwrap();
    let report = run(&import(
        dir.path(),
        &[("P", "code:ID(P){id-type:string}\n007\n")],
        &[],
    ))
    .unwrap();
    assert_eq!(
        report.schema[0].columns[0],
        ("code:ID(P)".to_string(), "string".to_string())
    );
}

#[test]
fn a_suffix_declares_the_type_like_the_option() {
    for cell in [
        "code:ID(Part):string",
        "code:ID(Part){id-type:string}:string",
        "code:ID(Part):String",
    ] {
        let dir = tempfile::tempdir().unwrap();
        run(&import(
            dir.path(),
            &[("Part", &format!("{cell}\n007\n"))],
            &[("F", ":START_ID(Part),:END_ID(Part)\n007,007\n")],
        ))
        .unwrap();
        let db = open_store(&dir.path().join("store"));
        assert_eq!(text(&db, "MATCH (n:Part) RETURN n.code"), "007", "{cell}");
    }
}

#[test]
fn a_suffix_and_an_option_that_disagree_are_a_header_error() {
    let dir = tempfile::tempdir().unwrap();
    let err = run(&import(
        dir.path(),
        &[("P", "c:ID(P){id-type:string}:int\n1\n")],
        &[],
    ))
    .unwrap_err();
    assert!(validation_message(err).contains("different types"));
}

#[test]
fn a_suffix_is_refused_on_an_endpoint_and_on_a_non_id_type() {
    for (nodes, rels, needle) in [
        (
            "id:ID(P)\n1\n",
            ":START_ID(P):string,:END_ID(P)\n1,1\n",
            "only ID takes a type suffix",
        ),
        (
            "id:ID(P):float\n1\n",
            ":START_ID(P),:END_ID(P)\n1,1\n",
            "'float' is not an id type",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let err = run(&import(dir.path(), &[("P", nodes)], &[("K", rels)])).unwrap_err();
        assert!(validation_message(err).contains(needle), "{needle}");
    }
}

#[test]
fn the_flag_sets_the_type_of_every_undeclared_group_and_a_header_wins() {
    let dir = tempfile::tempdir().unwrap();
    let mut o = import(
        dir.path(),
        &[
            ("A", "id:ID(A)\n007\n"),
            ("B", "id:ID(B){id-type:int}\n007\n"),
            ("C", "id:ID(C):string\n007\n"),
        ],
        &[("K", ":START_ID(A),:END_ID(A)\n007,007\n")],
    );
    o.id_type = Some(IdType::Text);
    run(&o).unwrap();
    let db = open_store(&dir.path().join("store"));
    assert_eq!(text(&db, "MATCH (n:A) RETURN n.id"), "007");
    assert_eq!(scalar(&db, "MATCH (n:B) RETURN n.id"), Value::Int(7));
    assert_eq!(text(&db, "MATCH (n:C) RETURN n.id"), "007");
    assert_eq!(count(&db, "MATCH (:A)-[r:K]->(:A) RETURN count(r)"), 1);
}

#[test]
fn the_flag_alone_keeps_leading_zeros_and_unset_still_detects() {
    let dir = tempfile::tempdir().unwrap();
    let mut o = import(dir.path(), &[("P", "code:ID(P)\n0123\n")], &[]);
    o.id_type = Some(IdType::Text);
    run(&o).unwrap();
    let db = open_store(&dir.path().join("store"));
    assert_eq!(text(&db, "MATCH (n:P) RETURN n.code"), "0123");
}

#[test]
fn a_declared_group_and_a_flag_of_the_other_type_conflict_across_files() {
    let dir = tempfile::tempdir().unwrap();
    let mut o = import(
        dir.path(),
        &[("P", "id:ID(P){id-type:int}\n1\n"), ("P", "id:ID(P)\n2\n")],
        &[],
    );
    o.id_type = Some(IdType::Text);
    assert!(validation_message(run(&o).unwrap_err()).contains("id group 'P'"));
}

#[test]
fn the_flag_spellings() {
    for (value, ty) in [
        ("string", IdType::Text),
        ("int", IdType::Integer),
        ("integer", IdType::Integer),
        ("LONG", IdType::Integer),
    ] {
        assert_eq!(IdType::parse_flag(value), Ok(ty), "{value}");
    }
    assert!(IdType::parse_flag("actual")
        .unwrap_err()
        .contains("no internal ids"));
    assert!(IdType::parse_flag("float")
        .unwrap_err()
        .contains("not an id type"));
}
