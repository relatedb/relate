//! The Bolt runner of the cross-surface parity gate (ADR-1054), string
//! hardening: every text case of
//! `testing/relate-test-support/parity/strings.json` runs over a real Bolt
//! connection with `$s` as a PackStream String, its answer is reduced by the
//! Bolt normalizer (`val_from_pack`, which applies only the PackStream value
//! encoding `docs/api/bolt/spec.md` documents) and judged by `judge_strings`
//! with the Rust API's answers first as the baseline.
//!
//! A Bolt 5 FAILURE carries the Neo4j `code` and the `message`; it carries no
//! `gql_status` (Bolt 6 is its own workstream), so the answer's GQLSTATUS is
//! absent and the judge reports that field on every failing case. Nothing here
//! hides it.
//!
//! The wire-only inputs (bytes a Rust `&str` cannot hold) are sent through a
//! raw PackStream String written by this harness. What Bolt does with them is
//! OBSERVED and printed, never expected: the only assertion is that the
//! server stays up and answers `RETURN 1` on a fresh connection.

mod common;

use common::packstream::{decode, Pack};
use common::{
    connect_and_hello, is_success, read_message, send, start_server, try_run_and_pull, Pulled,
    RunError,
};
use relate_test_support::parity::{
    judge_strings, load_string_cases, records_to_rows, rust_answers, Answer, Failure, Input,
    Outcome, Rows, StringCase, Surface, SurfaceAnswers, WireInput,
};
use std::io::Write;
use std::net::TcpStream;

const NO_PARAMS: Vec<(Pack, Pack)> = Vec::new();

fn answer_of(case: &StringCase, pulled: Result<Pulled, RunError>) -> Result<Answer, String> {
    match pulled {
        Ok(pulled) => {
            let summary = |key: &str| {
                pulled
                    .summary
                    .iter()
                    .find(|(k, _)| k.as_str() == Some(key))
                    .and_then(|(_, v)| v.as_str())
                    .map(str::to_string)
            };
            Ok(Answer {
                outcome: Outcome::Rows(Rows {
                    columns: pulled.fields.clone(),
                    rows: records_to_rows(&pulled.records)
                        .map_err(|e| format!("{}: {e}", case.id))?,
                    query_type: summary("type"),
                    namespace: summary("db"),
                    counters: None,
                    notifications: None,
                }),
                message: None,
            })
        }
        Err(RunError::Failure { code, message }) => Ok(Answer {
            outcome: Outcome::Failed(Failure {
                gql_status: None,
                neo4j_code: Some(code),
            }),
            message: Some(message),
        }),
        Err(RunError::Protocol(why)) => Err(format!("{}: {why}", case.id)),
    }
}

fn reset(session: &mut TcpStream) {
    send(session, 0x0F, vec![]);
    assert!(is_success(&read_message(session)), "RESET returns to READY");
}

/// Every text case on one server, with the graph emptied after each case so
/// no case sees another's nodes (the Rust runner opens a fresh store per case).
fn bolt_answers(cases: &[StringCase]) -> SurfaceAnswers {
    let server = start_server(&["--auth", "none"]);
    let mut session = connect_and_hello(&server.addr);
    let mut answers = Vec::new();
    let mut refused = Vec::new();
    for case in cases {
        let Some(text) = case.text() else { continue };
        for statement in case.setup_text() {
            try_run_and_pull(&mut session, &statement, NO_PARAMS)
                .unwrap_or_else(|e| panic!("{}: setup `{statement}`: {e:?}", case.id));
        }
        let params = vec![(Pack::String("s".into()), Pack::String(text.into()))];
        let pulled = try_run_and_pull(&mut session, &case.statement_text(), params);
        if pulled.is_err() {
            reset(&mut session);
        }
        match answer_of(case, pulled) {
            Ok(answer) => answers.push((case.id.clone(), answer)),
            Err(why) => refused.push(why),
        }
        try_run_and_pull(&mut session, "MATCH (n) DETACH DELETE n", NO_PARAMS)
            .unwrap_or_else(|e| panic!("{}: cleanup: {e:?}", case.id));
    }
    assert!(
        refused.is_empty(),
        "Bolt answers not normalized: {refused:?}"
    );
    answers
}

#[test]
fn bolt_answers_every_string_case_as_the_documents_decide_and_as_the_rust_api_does() {
    let all = load_string_cases();
    let cases: Vec<StringCase> = all.into_iter().filter(|c| c.text().is_some()).collect();
    assert!(!cases.is_empty(), "no text case to run");
    let runs = vec![
        (Surface::RustApi, rust_answers(&cases)),
        (Surface::Bolt, bolt_answers(&cases)),
    ];
    match judge_strings(&cases, &runs) {
        Ok(summary) => {
            println!("{summary}");
            eprintln!("{summary}");
        }
        Err(message) => panic!("{message}"),
    }
}

/// A RUN whose `$s` is a PackStream String holding exactly `raw`, written
/// byte for byte (the engine-side `Pack::String` is a Rust `String` and
/// cannot carry invalid UTF-8): struct(2) 0x10, the statement, a one-entry map.
fn raw_run(statement: &str, raw: &[u8]) -> Vec<u8> {
    fn string(out: &mut Vec<u8>, bytes: &[u8]) {
        match bytes.len() {
            n @ 0..=15 => out.push(0x80 | u8::try_from(n).expect("tiny string length")),
            n @ 16..=255 => out.extend([0xD0, u8::try_from(n).expect("8-bit string length")]),
            n => {
                out.push(0xD1);
                out.extend(
                    u16::try_from(n)
                        .expect("raw probe input fits one Bolt chunk")
                        .to_be_bytes(),
                );
            }
        }
        out.extend(bytes);
    }
    let mut payload = vec![0xB2, 0x10];
    string(&mut payload, statement.as_bytes());
    payload.push(0xA1);
    string(&mut payload, b"s");
    string(&mut payload, raw);
    let mut framed = u16::try_from(payload.len())
        .expect("raw probe input fits one Bolt chunk")
        .to_be_bytes()
        .to_vec();
    framed.extend(payload);
    framed.extend([0, 0]);
    framed
}

/// What Bolt did with one raw parameter, as one line. Never an expectation.
fn observe(addr: &str, raw: &[u8]) -> String {
    let mut session = connect_and_hello(addr);
    session
        .write_all(&raw_run("RETURN $s AS r", raw))
        .expect("the raw RUN is written");
    let run = match relate_bolt::protocol::read_message(&mut session) {
        Ok(payload) => decode(&payload),
        Err(e) => return format!("connection ended before a reply: {e}"),
    };
    match run {
        Ok(Pack::Struct { tag: 0x70, .. }) => {
            send(
                &mut session,
                0x3F,
                vec![Pack::Map(vec![(Pack::String("n".into()), Pack::Int(-1))])],
            );
            let mut records = Vec::new();
            loop {
                match relate_bolt::protocol::read_message(&mut session).map(|p| decode(&p)) {
                    Ok(Ok(Pack::Struct { tag: 0x71, fields })) => records.push(fields),
                    Ok(Ok(Pack::Struct { tag: 0x70, .. })) => {
                        return format!("SUCCESS, records {records:?}")
                    }
                    Ok(Ok(Pack::Struct { tag: 0x7F, fields })) => {
                        return format!("FAILURE {fields:?}")
                    }
                    other => return format!("unreadable reply while pulling: {other:?}"),
                }
            }
        }
        Ok(Pack::Struct { tag: 0x7F, fields }) => format!("FAILURE on RUN {fields:?}"),
        other => format!("unexpected reply to RUN: {other:?}"),
    }
}

#[test]
fn bolt_observed_wire_behaviour_for_bytes_a_rust_string_cannot_hold() {
    let server = start_server(&["--auth", "none"]);
    let mut lines = Vec::new();
    for case in load_string_cases() {
        let Input::Wire(WireInput::Utf8(raw)) = &case.input else {
            continue;
        };
        let hex = relate_test_support::hex(raw);
        lines.push(format!(
            "{} bytes={hex} -> {}",
            case.id,
            observe(&server.addr, raw)
        ));
        // The only assertion: the server is still up and answers.
        let mut fresh = connect_and_hello(&server.addr);
        let pulled = try_run_and_pull(&mut fresh, "RETURN 1 AS n", NO_PARAMS)
            .unwrap_or_else(|e| panic!("{}: the server stopped answering: {e:?}", case.id));
        assert_eq!(pulled.records, vec![vec![Pack::Int(1)]], "{}", case.id);
    }
    assert!(!lines.is_empty(), "no wire-only input ran");
    let block = format!(
        "\n######## OBSERVED WIRE BEHAVIOUR (bolt): what the server did, never an expectation; asserted only: it stays up and answers RETURN 1 ########\n{}\n######## END OBSERVED WIRE BEHAVIOUR ########\n",
        lines.join("\n")
    );
    println!("{block}");
    eprintln!("{block}");
}
