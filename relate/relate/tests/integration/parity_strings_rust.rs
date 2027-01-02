//! The string-hardening run of the cross-surface parity gate (ADR-1054),
//! Rust-API side: every case of
//! `testing/relate-test-support/parity/strings.json` runs against the
//! embedded API and is judged by the kit (decided cases against the
//! documented value, undecided cases listed for review), and every string
//! input must survive a WAL-tail reopen and a post-checkpoint reopen
//! byte-for-byte on the Native and Memory VFS.
//!
//! The Bolt and HTTP runners read the same case file, take this runner's
//! answers (`rust_answers`) as the baseline and call the same `judge_strings`.

use crate::common;
use relate::test_opts::writable;
use relate::{Database, Value};
use relate_storage::{MemoryVfs, Vfs};
use relate_test_support::parity::{
    judge_strings, load_string_cases, rust_answers, StringCase, Surface,
};
use relate_test_support::remediation;
use std::sync::Arc;

#[test]
fn the_rust_api_answers_every_string_case_as_the_documents_decide() {
    let cases = load_string_cases();
    let runs = vec![(Surface::RustApi, rust_answers(&cases))];
    match judge_strings(&cases, &runs) {
        Ok(summary) => {
            // Printed loud at the end of the run (visible with --nocapture
            // and in any failing run's captured output).
            println!("{summary}");
            eprintln!("{summary}");
        }
        Err(message) => panic!("{message}"),
    }
}

#[test]
fn a_string_case_answers_the_same_way_twice() {
    let cases = load_string_cases();
    assert_eq!(
        rust_answers(&cases),
        rust_answers(&cases),
        "an answer must be deterministic for the gate to be one"
    );
}

/// The gate's persistence failure: why, how to fix it, where to escalate.
fn persistence_failure(message: &str) -> String {
    remediation::with_block(
        message,
        "cross-surface parity (strings): persistence",
        "ADR-1054: a string property value is byte-equal after a WAL-tail reopen and after a checkpoint reopen, on the Native and the Memory VFS",
        "fix the storage path that changed the bytes (WAL record, snapshot codec); never normalize the compared bytes or skip the input",
        "the change is in the snapshot or WAL format itself, or an input cannot be stored by design (that needs an ADR and a documented rule)",
    )
}

type Stored = Vec<(i64, String)>;

fn read_all(db: &Database) -> Stored {
    let mut conn = db.connect().expect("connect");
    let result = conn
        .query("MATCH (n:Str) RETURN n.i AS i, n.s AS s ORDER BY i")
        .expect("read back the stored strings");
    result
        .rows
        .iter()
        .map(|row| match row.as_slice() {
            [Value::Int(i), Value::String(s)] => (*i, s.to_string()),
            other => panic!("a stored row is (i, s string), got {other:?}"),
        })
        .collect()
}

/// Stores every text input as its own node; returns the indexes the engine
/// refused to write, with its message (a refusal is listed, never hidden).
fn write_all(db: &Database, inputs: &[&str]) -> Vec<(usize, String)> {
    let mut conn = db.connect().expect("connect");
    inputs
        .iter()
        .enumerate()
        .filter_map(|(i, text)| {
            let params = std::collections::BTreeMap::from([
                ("i".to_string(), Value::Int(i as i64)),
                ("s".to_string(), Value::String(Arc::from(*text))),
            ]);
            conn.query_with_params("CREATE (:Str {i: $i, s: $s})", params)
                .err()
                .map(|e| (i, e.to_string()))
        })
        .collect()
}

/// Every way a stored set can differ from the inputs it was written from:
/// an input the engine refused, a live value that is not its input, and,
/// after each reopen, a count that is not the input count or a value that is
/// not byte-equal to its input. Empty is the only passing answer.
fn persistence_problems(
    label: &str,
    inputs: &[&str],
    refused: &[(usize, String)],
    stages: &[(&str, &Stored)],
) -> Vec<String> {
    let mut problems: Vec<String> = refused
        .iter()
        .map(|(i, m)| format!("{label}: input #{i} {:?} was refused: {m}", inputs[*i]))
        .collect();
    for (stage, got) in stages {
        if got.len() != inputs.len() {
            problems.push(format!(
                "{label}: {stage} holds {} strings, {} were written",
                got.len(),
                inputs.len()
            ));
        }
        for (i, text) in inputs.iter().enumerate() {
            match got.iter().find(|(at, _)| usize::try_from(*at) == Ok(i)) {
                None => problems.push(format!(
                    "{label}: input #{i} {text:?} is missing at the {stage}"
                )),
                Some((_, now)) if now.as_bytes() != text.as_bytes() => problems.push(format!(
                    "{label}: input #{i} {text:?} reads {now:?} at the {stage}"
                )),
                Some(_) => {}
            }
        }
    }
    problems
}

/// One store lifecycle over a way to open it: write, read live, drop (the
/// WAL holds the writes, no checkpoint), reopen, checkpoint, drop, reopen.
fn lifecycle(label: &str, inputs: &[&str], open: &dyn Fn() -> Database, wal_tail: &dyn Fn()) {
    assert!(!inputs.is_empty(), "{label}: no string input to store");
    let db = open();
    let refused = write_all(&db, inputs);
    let live = read_all(&db);
    drop(db);
    wal_tail();

    let after_wal = read_all(&open());
    let db = open();
    db.checkpoint().expect("checkpoint");
    drop(db);
    let after_checkpoint = read_all(&open());

    let problems = persistence_problems(
        label,
        inputs,
        &refused,
        &[
            ("live read", &live),
            ("WAL-tail reopen", &after_wal),
            ("post-checkpoint reopen", &after_checkpoint),
        ],
    );
    assert!(
        problems.is_empty(),
        "{}",
        persistence_failure(&problems.join("\n"))
    );
}

fn text_inputs(cases: &[StringCase]) -> Vec<&str> {
    let mut inputs: Vec<&str> = cases.iter().filter_map(StringCase::text).collect();
    inputs.sort_unstable();
    inputs.dedup();
    inputs
}

#[test]
fn string_values_are_byte_equal_after_a_wal_tail_and_a_checkpoint_reopen_on_the_native_vfs() {
    let cases = load_string_cases();
    let inputs = text_inputs(&cases);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("strings");
    let open = || common::env_seam::open(relate_test_support::uri(&path), writable());
    lifecycle("native vfs", &inputs, &open, &|| {
        // Not vacuous: the first reopen replays a WAL no checkpoint covers.
        assert!(
            !relate::test_opts::wal_segments(&path).is_empty(),
            "the store holds no WAL segment to replay"
        );
    });
}

#[test]
fn string_values_are_byte_equal_after_a_wal_tail_and_a_checkpoint_reopen_on_the_memory_vfs() {
    let cases = load_string_cases();
    let inputs = text_inputs(&cases);
    let vfs = Arc::new(MemoryVfs::new());
    let open = || common::env_seam::open_vfs(Arc::clone(&vfs) as Arc<dyn Vfs>, writable());
    lifecycle("memory vfs", &inputs, &open, &|| {});
}

#[test]
fn the_persistence_comparison_goes_red_on_a_dropped_an_altered_and_a_refused_input() {
    let inputs = ["a", "e\u{301}", "x"];
    let whole: Stored = vec![(0, "a".into()), (1, "e\u{301}".into()), (2, "x".into())];
    let stages = |s: &Stored| persistence_problems("t", &inputs, &[], &[("stage", s)]);
    assert!(stages(&whole).is_empty(), "the intact set passes");

    let mut dropped = whole.clone();
    dropped.remove(1);
    assert!(
        stages(&dropped)
            .iter()
            .any(|p| p.contains("holds 2 strings"))
            && stages(&dropped).iter().any(|p| p.contains("is missing")),
        "a dropped input is red"
    );

    let mut altered = whole.clone();
    altered[1].1 = "\u{e9}".into();
    assert!(
        stages(&altered).iter().any(|p| p.contains("reads")),
        "a value changed to its NFC form is red"
    );

    let refused = vec![(2usize, "refused".to_string())];
    assert!(
        !persistence_problems("t", &inputs, &refused, &[("stage", &whole)]).is_empty(),
        "a refused input is red"
    );
}

#[test]
fn the_persistence_failure_carries_the_remediation_block() {
    remediation::assert_block(&persistence_failure("a string changed"));
}
