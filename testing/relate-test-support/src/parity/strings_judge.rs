//! The verdict of the string-hardening run (ADR-1054): each surface's
//! answers checked against the documented value, every surface compared with
//! the first, and the undecided cases printed for review.

use super::capability::not_carried;
use super::known::excusing_ticket;
use super::outcome::{compare, Divergence, Failure, Field, Outcome, Surface, ABSENT};
use super::strings::{Answer, Expected, StringCase};
use super::val::Val;
use crate::remediation;
use std::fmt::Write as _;

/// One surface's answers, by case id.
pub type SurfaceAnswers = Vec<(String, Answer)>;

fn answer_of<'a>(answers: &'a SurfaceAnswers, id: &str) -> Option<&'a Answer> {
    answers.iter().find(|(a, _)| a == id).map(|(_, a)| a)
}

/// The fields a string answer is compared on. Result metadata (query type,
/// namespace, counters, notifications) is the scenario gate's business and
/// stays out of this comparison.
fn is_answer_field(field: &Field) -> bool {
    match field {
        Field::Kind
        | Field::Columns
        | Field::RowCount
        | Field::Cell { .. }
        | Field::GqlStatus
        | Field::Neo4jCode => true,
        Field::QueryType
        | Field::Namespace
        | Field::Counter(_)
        | Field::Notifications
        | Field::Message => false,
    }
}

fn shown(answer: &Answer) -> String {
    match &answer.outcome {
        Outcome::Rows(r) => {
            let rows: Vec<String> = r
                .rows
                .iter()
                .map(|row| row.iter().map(Val::show).collect::<Vec<_>>().join(", "))
                .collect();
            format!("rows {:?} [{}]", r.columns, rows.join(" | "))
        }
        Outcome::Failed(Failure {
            gql_status,
            neo4j_code,
        }) => format!(
            "failed {} {} \"{}\"",
            gql_status.as_deref().unwrap_or(ABSENT),
            neo4j_code.as_deref().unwrap_or(ABSENT),
            answer.message.as_deref().unwrap_or(ABSENT)
        ),
    }
}

fn kind_divergence(case: &str, surface: Surface, expected: &str, got: String) -> Divergence {
    Divergence {
        scenario: case.into(),
        surface,
        field: Field::Kind,
        expected: expected.into(),
        got,
    }
}

/// Checks one answer against the documented expectation. Undecided: nothing.
fn check_expected(case: &StringCase, surface: Surface, answer: &Answer) -> Vec<Divergence> {
    let at = |field: Field, expected: String, got: String| Divergence {
        scenario: case.id.clone(),
        surface,
        field,
        expected,
        got,
    };
    match (&case.expected, &answer.outcome) {
        (Expected::Undecided, _) => Vec::new(),
        (Expected::Value(want), Outcome::Rows(rows)) => {
            if rows.rows.len() != 1 {
                return vec![at(Field::RowCount, "1".into(), rows.rows.len().to_string())];
            }
            match rows.rows[0].as_slice() {
                [got] if got == want => Vec::new(),
                [got] => vec![at(Field::Cell { row: 0, col: 0 }, want.show(), got.show())],
                cells => vec![at(
                    Field::Cell { row: 0, col: 0 },
                    "1 cell".into(),
                    format!("{} cells", cells.len()),
                )],
            }
        }
        (Expected::Rows(want), Outcome::Rows(rows)) => {
            let mut out = Vec::new();
            if rows.rows.len() != want.len() {
                out.push(at(
                    Field::RowCount,
                    want.len().to_string(),
                    rows.rows.len().to_string(),
                ));
            }
            for (r, (w, g)) in want.iter().zip(&rows.rows).enumerate() {
                if w.len() != g.len() {
                    out.push(at(
                        Field::Cell {
                            row: r,
                            col: w.len().min(g.len()),
                        },
                        format!("{} cells", w.len()),
                        format!("{} cells", g.len()),
                    ));
                    continue;
                }
                for (c, (wv, gv)) in w.iter().zip(g).enumerate() {
                    if wv != gv {
                        out.push(at(Field::Cell { row: r, col: c }, wv.show(), gv.show()));
                    }
                }
            }
            out
        }
        (Expected::Rows(want), Outcome::Failed(_)) => {
            let rows: Vec<String> = want
                .iter()
                .map(|r| r.iter().map(Val::show).collect::<Vec<_>>().join(", "))
                .collect();
            vec![kind_divergence(
                &case.id,
                surface,
                &rows.join(" | "),
                shown(answer),
            )]
        }
        (Expected::Value(want), Outcome::Failed(_)) => {
            vec![kind_divergence(
                &case.id,
                surface,
                &want.show(),
                shown(answer),
            )]
        }
        (Expected::Error { .. }, Outcome::Rows(_)) => {
            vec![kind_divergence(&case.id, surface, "failed", shown(answer))]
        }
        (
            Expected::Error {
                neo4j_code,
                message_contains,
            },
            Outcome::Failed(failure),
        ) => {
            let mut out = Vec::new();
            // A surface that returns no code is a known gap the scenario
            // gate tracks; only a different code is a finding here.
            if let Some(got) = failure.neo4j_code.as_ref().filter(|got| *got != neo4j_code) {
                out.push(at(Field::Neo4jCode, neo4j_code.clone(), got.clone()));
            }
            if let Some(want) = message_contains.as_ref().filter(|want| {
                !answer
                    .message
                    .as_ref()
                    .is_some_and(|m| m.contains(want.as_str()))
            }) {
                out.push(at(
                    Field::Message,
                    format!("a message containing `{want}`"),
                    answer.message.clone().unwrap_or_else(|| ABSENT.into()),
                ));
            }
            out
        }
    }
}

fn agree(
    case: &str,
    surface: Surface,
    expected: &Answer,
    got: &Answer,
) -> impl Iterator<Item = Divergence> {
    compare(case, surface, &expected.outcome, &got.outcome)
        .into_iter()
        .filter(|d| is_answer_field(&d.field))
}

/// Every divergence of the run, typed. `runs[0]` is the baseline every other
/// surface is compared with (the Rust API, which the reference file already
/// anchors); a case a surface defers needs no answer from it.
pub fn divergences(cases: &[StringCase], runs: &[(Surface, SurfaceAnswers)]) -> Vec<Divergence> {
    let mut out = Vec::new();
    for case in cases {
        for (surface, answers) in runs {
            let Some(answer) = answer_of(answers, &case.id) else {
                if case.deferred_on(*surface).is_none() {
                    out.push(kind_divergence(
                        &case.id,
                        *surface,
                        "an answer",
                        ABSENT.into(),
                    ));
                }
                continue;
            };
            out.extend(check_expected(case, *surface, answer));
            if let Some((base, baseline)) = runs.first().filter(|(s, _)| s != surface) {
                match answer_of(baseline, &case.id) {
                    Some(first) => {
                        out.extend(agree(&case.id, *surface, first, answer).map(|mut d| {
                            d.expected = format!("{} (as on {})", d.expected, base.name());
                            d
                        }));
                    }
                    // Nothing to compare with is a divergence, never a skip:
                    // for an undecided case agreement is the only assertion.
                    None if case.deferred_on(*base).is_none() => out.push(kind_divergence(
                        &case.id,
                        *surface,
                        &format!("the {} baseline answer to compare with", base.name()),
                        ABSENT.into(),
                    )),
                    None => {}
                }
            }
            if let Some(other_id) = case.same_as.as_deref() {
                let name = format!("{} (same_as {other_id})", case.id);
                match answer_of(answers, other_id) {
                    Some(other) => out.extend(agree(&name, *surface, other, answer)),
                    None if cases
                        .iter()
                        .find(|c| c.id == other_id)
                        .is_some_and(|c| c.deferred_on(*surface).is_some()) => {}
                    None => out.push(kind_divergence(
                        &name,
                        *surface,
                        &format!("an answer to {other_id} to compare with"),
                        ABSENT.into(),
                    )),
                }
            }
        }
    }
    out
}

/// The loud block of every undecided case's answers per surface, printed
/// when the run ends so a reviewer can decide each from the documents.
pub fn undecided_summary(cases: &[StringCase], runs: &[(Surface, SurfaceAnswers)]) -> String {
    let undecided: Vec<&StringCase> = cases
        .iter()
        .filter(|c| c.expected == Expected::Undecided)
        .collect();
    let mut out = format!(
        "\n######## UNDECIDED STRING CASES: {} (the documents are silent; answers for review, nothing is asserted but agreement) ########\n",
        undecided.len()
    );
    for case in undecided {
        let _ = writeln!(out, "{}  [{}]", case.id, case.rationale);
        for (surface, answers) in runs {
            let line = answer_of(answers, &case.id).map_or_else(
                || {
                    format!(
                        "not run: {}",
                        case.deferred_on(*surface).unwrap_or("NO ANSWER")
                    )
                },
                shown,
            );
            let _ = writeln!(out, "    {:<6} {line}", surface.name());
        }
    }
    out.push_str("######## END UNDECIDED STRING CASES ########\n");
    out
}

fn describe(d: &Divergence) -> String {
    format!(
        "  {} on {}: {:?} expected {}, got {}",
        d.scenario,
        d.surface.name(),
        d.field,
        d.expected,
        d.got
    )
}

/// One field a surface does not return that the run excused, and why.
struct Excused<'a> {
    divergence: &'a Divergence,
    by: String,
}

/// Splits the divergences into the excused ones (the surface's own spec says
/// its envelope does not carry the field, or a `KNOWN_DIVERGENCES` entry
/// names it) and the rest, which fail the run.
fn partition(found: &[Divergence]) -> (Vec<Excused<'_>>, Vec<&Divergence>) {
    let mut excused = Vec::new();
    let mut failing = Vec::new();
    for d in found {
        let by = not_carried(d.surface, d)
            .map(|c| format!("not carried per {}", c.spec))
            .or_else(|| excusing_ticket(d.surface, d).map(|t| format!("known divergence {t}")));
        match by {
            Some(by) => excused.push(Excused { divergence: d, by }),
            None => failing.push(d),
        }
    }
    (excused, failing)
}

/// One line per excused field and a count line: nothing is excused silently.
fn excused_summary(excused: &[Excused<'_>]) -> String {
    let mut out = format!(
        "\n######## EXCUSED FIELDS: {} (a field the surface's spec says it does not carry, or a known divergence; listed, never hidden) ########\n",
        excused.len()
    );
    for e in excused {
        let _ = writeln!(
            out,
            "  {} {:?} {} - {}",
            e.divergence.surface.name(),
            e.divergence.field,
            e.divergence.scenario,
            e.by
        );
    }
    let _ = writeln!(out, "excused: {} field(s)", excused.len());
    out.push_str("######## END EXCUSED FIELDS ########\n");
    out
}

fn failure_message(divergences: &[&Divergence], summary: &str) -> String {
    let list: Vec<String> = divergences.iter().map(|d| describe(d)).collect();
    remediation::with_block(
        &format!(
            "string hardening: {} divergence(s) between a surface and its documented value, or between surfaces:\n{}\n{summary}",
            divergences.len(),
            list.join("\n")
        ),
        "cross-surface parity (strings)",
        "ADR-1054: every surface answers a string statement as the Rust API does, and a case the docs decide is pinned to the documented value, cited by line in strings.json",
        "fix the surface or the engine until the answer is the documented one; where a document is wrong, change the document through an ADR first. Never change an expected value to match what an engine returns, never add an allowlist or skip an undecided case",
        "the documents and the engine disagree, an undecided case needs a ruling (decide it from a document line, then give it that value), or a surface cannot represent an input",
    )
}

/// Judges the whole run. `Ok` carries the summaries to print (the undecided
/// cases and the excused fields); `Err` is the failure message with its
/// remediation block. A field excused here never hides a cell, row, column,
/// message or carried code.
pub fn judge_strings(
    cases: &[StringCase],
    runs: &[(Surface, SurfaceAnswers)],
) -> Result<String, String> {
    let found = divergences(cases, runs);
    let (excused, failing) = partition(&found);
    let summary = format!(
        "{}{}",
        undecided_summary(cases, runs),
        excused_summary(&excused)
    );
    if failing.is_empty() {
        Ok(summary)
    } else {
        Err(failure_message(&failing, &summary))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parity::strings::{Input, StringCase};
    use crate::parity::Rows;

    fn case(id: &str, expected: Expected) -> StringCase {
        StringCase {
            id: id.into(),
            input: Input::Text("x".into()),
            setup: vec![],
            statement: "RETURN $s AS r".into(),
            expected,
            rationale: "docs/a.md:1 - x".into(),
            same_as: None,
            deviation: None,
            deferred: vec![],
        }
    }

    fn rows(cells: Vec<Vec<Val>>) -> Answer {
        Answer {
            outcome: Outcome::Rows(Rows {
                columns: vec!["r".into()],
                rows: cells,
                query_type: Some("r".into()),
                namespace: Some("neo4j".into()),
                counters: None,
                notifications: None,
            }),
            message: None,
        }
    }

    fn one(v: Val) -> Answer {
        rows(vec![vec![v]])
    }

    fn failed(code: Option<&str>, message: Option<&str>) -> Answer {
        Answer {
            outcome: Outcome::Failed(Failure {
                gql_status: Some("42N06".into()),
                neo4j_code: code.map(str::to_string),
            }),
            message: message.map(str::to_string),
        }
    }

    fn runs(a: Answer) -> Vec<(Surface, SurfaceAnswers)> {
        vec![(Surface::RustApi, vec![("c".into(), a)])]
    }

    fn fields(cases: &[StringCase], runs: &[(Surface, SurfaceAnswers)]) -> Vec<Field> {
        divergences(cases, runs)
            .into_iter()
            .map(|d| d.field)
            .collect()
    }

    const SYNTAX: &str = "Neo.ClientError.Statement.SyntaxError";

    /// The gate proves it can fail: one mutation of the answer per
    /// divergence kind must come back as exactly that typed divergence.
    #[test]
    fn each_divergence_kind_is_found_as_its_own_field() {
        let value = [case("c", Expected::Value(Val::Int(1)))];
        let ok = runs(one(Val::Int(1)));
        assert!(divergences(&value, &ok).is_empty());
        let cell = |v: Val| fields(&value, &runs(one(v)));
        assert_eq!(cell(Val::Int(2)), vec![Field::Cell { row: 0, col: 0 }]);
        assert_eq!(cell(Val::float(1.0)), vec![Field::Cell { row: 0, col: 0 }]);
        assert_eq!(cell(Val::Null), vec![Field::Cell { row: 0, col: 0 }]);
        assert_eq!(fields(&value, &runs(rows(vec![]))), vec![Field::RowCount]);
        assert_eq!(
            fields(
                &value,
                &runs(rows(vec![vec![Val::Int(1)], vec![Val::Int(1)]]))
            ),
            vec![Field::RowCount]
        );
        assert_eq!(
            fields(&value, &runs(rows(vec![vec![Val::Int(1), Val::Int(1)]]))),
            vec![Field::Cell { row: 0, col: 0 }]
        );
        assert_eq!(
            fields(&value, &runs(failed(Some(SYNTAX), Some("m")))),
            vec![Field::Kind]
        );

        let error = [case(
            "c",
            Expected::Error {
                neo4j_code: SYNTAX.into(),
                message_contains: Some("42I11".into()),
            },
        )];
        assert!(divergences(&error, &runs(failed(Some(SYNTAX), Some("x 42I11 y")))).is_empty());
        assert_eq!(
            fields(
                &error,
                &runs(failed(
                    Some("Neo.ClientError.Statement.TypeError"),
                    Some("42I11")
                ))
            ),
            vec![Field::Neo4jCode]
        );
        assert_eq!(
            fields(&error, &runs(failed(Some(SYNTAX), Some("another text")))),
            vec![Field::Message]
        );
        assert_eq!(
            fields(&error, &runs(failed(Some(SYNTAX), None))),
            vec![Field::Message]
        );
        assert_eq!(fields(&error, &runs(one(Val::Int(1)))), vec![Field::Kind]);

        // A source that names only the code pins the code and no message.
        let code_only = [case(
            "c",
            Expected::Error {
                neo4j_code: SYNTAX.into(),
                message_contains: None,
            },
        )];
        assert!(divergences(&code_only, &runs(failed(Some(SYNTAX), None))).is_empty());
        assert_eq!(
            fields(
                &code_only,
                &runs(failed(Some("Neo.ClientError.Statement.TypeError"), None))
            ),
            vec![Field::Neo4jCode]
        );

        // Rows are every row in order: a reordered or short result differs.
        let ordered = [case(
            "c",
            Expected::Rows(vec![vec![Val::Int(1)], vec![Val::Int(2)]]),
        )];
        assert!(divergences(
            &ordered,
            &runs(rows(vec![vec![Val::Int(1)], vec![Val::Int(2)]]))
        )
        .is_empty());
        assert_eq!(
            fields(
                &ordered,
                &runs(rows(vec![vec![Val::Int(2)], vec![Val::Int(1)]]))
            ),
            vec![
                Field::Cell { row: 0, col: 0 },
                Field::Cell { row: 1, col: 0 }
            ]
        );
        assert_eq!(
            fields(&ordered, &runs(rows(vec![vec![Val::Int(1)]]))),
            vec![Field::RowCount]
        );
        assert_eq!(
            fields(&ordered, &runs(failed(Some(SYNTAX), None))),
            vec![Field::Kind]
        );
    }

    #[test]
    fn a_surface_that_differs_from_the_rust_api_is_found_on_an_undecided_case() {
        let undecided = [case("c", Expected::Undecided)];
        let base = (
            Surface::RustApi,
            vec![("c".to_string(), one(Val::Str("a".into())))],
        );
        let other = |a: Answer| vec![base.clone(), (Surface::Bolt, vec![("c".to_string(), a)])];
        assert!(divergences(&undecided, &other(one(Val::Str("a".into())))).is_empty());
        let d = divergences(&undecided, &other(one(Val::Str("b".into()))));
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(
            (d[0].surface, d[0].field.clone()),
            (Surface::Bolt, Field::Cell { row: 0, col: 0 })
        );
        let d = divergences(&undecided, &other(failed(Some(SYNTAX), Some("m"))));
        assert_eq!(d[0].field, Field::Kind);
        // Metadata the scenario gate owns never fails a string comparison.
        let mut meta = one(Val::Str("a".into()));
        if let Outcome::Rows(r) = &mut meta.outcome {
            r.query_type = None;
            r.namespace = None;
        }
        assert!(divergences(&undecided, &other(meta)).is_empty());
    }

    #[test]
    fn a_missing_answer_is_a_divergence_unless_the_case_defers_the_surface() {
        let mut deferred = case("c", Expected::Undecided);
        let empty = vec![(Surface::RustApi, vec![])];
        assert_eq!(
            fields(std::slice::from_ref(&deferred), &empty),
            vec![Field::Kind]
        );
        deferred.deferred.push((Surface::RustApi, "why".into()));
        assert!(divergences(&[deferred], &empty).is_empty());
    }

    #[test]
    fn a_missing_baseline_answer_is_red_for_an_undecided_case_unless_the_baseline_defers() {
        let mut c = case("c", Expected::Undecided);
        let runs = |baseline: Vec<(String, Answer)>| {
            vec![
                (Surface::RustApi, baseline),
                (Surface::Bolt, vec![("c".to_string(), one(Val::Int(1)))]),
            ]
        };
        // (a) no baseline answer: agreement is the only assertion, so red.
        let d = divergences(std::slice::from_ref(&c), &runs(vec![]));
        assert!(
            d.iter()
                .any(|d| d.surface == Surface::Bolt && d.field == Field::Kind),
            "the compared surface names the missing baseline: {d:?}"
        );
        let message = judge_strings(std::slice::from_ref(&c), &runs(vec![])).unwrap_err();
        remediation::assert_block(&message);
        // (c) a case deferred with a reason on the baseline is not red.
        c.deferred.push((Surface::RustApi, "wire only".into()));
        assert!(divergences(&[c], &runs(vec![])).is_empty());
    }

    #[test]
    fn a_missing_same_as_answer_is_red_unless_the_target_defers_that_surface() {
        let lit = case("lit", Expected::Undecided);
        let mut param = case("p", Expected::Undecided);
        param.same_as = Some("lit".into());
        let run = |lit_answers: Vec<(String, Answer)>| {
            let mut answers = vec![("p".to_string(), one(Val::Int(1)))];
            answers.extend(lit_answers);
            vec![(Surface::RustApi, answers)]
        };
        // (b) the target has no answer on the surface: red, never a skip.
        let d = divergences(&[lit.clone(), param.clone()], &run(vec![]));
        assert!(
            d.iter()
                .any(|d| d.scenario.contains("same_as lit") && d.field == Field::Kind),
            "{d:?}"
        );
        // The target deferring that surface is the only excuse.
        let mut deferring = lit;
        deferring.deferred.push((Surface::RustApi, "why".into()));
        assert!(!divergences(&[deferring, param], &run(vec![]))
            .iter()
            .any(|d| d.scenario.contains("same_as")));
    }

    #[test]
    fn a_case_that_must_answer_like_another_is_compared_on_the_same_surface() {
        let mut param = case("p", Expected::Undecided);
        param.same_as = Some("lit".into());
        let lit = case("lit", Expected::Value(Val::Int(1)));
        let run = |p: i64| {
            vec![(
                Surface::RustApi,
                vec![
                    ("lit".to_string(), one(Val::Int(1))),
                    ("p".to_string(), one(Val::Int(p))),
                ],
            )]
        };
        let cases = [lit, param];
        assert!(divergences(&cases, &run(1)).is_empty());
        let d = divergences(&cases, &run(2));
        assert_eq!(d.len(), 1, "{d:?}");
        assert!(d[0].scenario.contains("same_as lit"), "{:?}", d[0]);
    }

    #[test]
    fn the_undecided_summary_is_loud_and_lists_every_surface_answer() {
        let cases = [
            case("c", Expected::Undecided),
            case("decided", Expected::Value(Val::Int(1))),
        ];
        let run = vec![
            (
                Surface::RustApi,
                vec![("c".to_string(), one(Val::Str("A".into())))],
            ),
            (
                Surface::Bolt,
                vec![("c".to_string(), failed(None, Some("boom")))],
            ),
        ];
        let summary = undecided_summary(&cases, &run);
        assert!(summary.contains("UNDECIDED STRING CASES: 1"), "{summary}");
        assert!(
            summary.contains("rust") && summary.contains("[\"str\",\"A\"]"),
            "{summary}"
        );
        assert!(
            summary.contains("bolt") && summary.contains("boom"),
            "{summary}"
        );
        assert!(
            !summary.contains("decided  ["),
            "a decided case is not listed: {summary}"
        );
    }

    #[test]
    fn a_failing_run_carries_the_remediation_block_and_a_passing_run_the_summary() {
        let cases = [case("c", Expected::Value(Val::Int(1)))];
        let message = judge_strings(&cases, &runs(one(Val::Int(2)))).unwrap_err();
        remediation::assert_block(&message);
        assert!(message.contains("c on rust"), "{message}");
        assert!(
            message.contains("cross-surface parity (strings)"),
            "{message}"
        );
        let ok = judge_strings(&cases, &runs(one(Val::Int(1)))).unwrap();
        assert!(ok.contains("UNDECIDED STRING CASES: 0"), "{ok}");
    }

    fn failure(gql: Option<&str>, code: Option<&str>) -> Answer {
        Answer {
            outcome: Outcome::Failed(Failure {
                gql_status: gql.map(str::to_string),
                neo4j_code: code.map(str::to_string),
            }),
            message: Some("42I11 text".into()),
        }
    }

    /// The Rust API's failure as the baseline, then `surface`'s answer.
    fn two(surface: Surface, theirs: Answer) -> Result<String, String> {
        let cases = [case("c", Expected::Undecided)];
        let rust = failure(Some("42N06"), Some(SYNTAX));
        judge_strings(
            &cases,
            &[
                (Surface::RustApi, vec![("c".into(), rust)]),
                (surface, vec![("c".into(), theirs)]),
            ],
        )
    }

    #[test]
    fn a_field_the_spec_says_is_not_carried_is_excused_and_printed_per_case() {
        // Bolt 5 carries code and message, not the status.
        let ok = two(Surface::Bolt, failure(None, Some(SYNTAX))).expect("excused");
        assert!(ok.contains("EXCUSED FIELDS: 1"), "{ok}");
        assert!(
            ok.contains("bolt GqlStatus c - not carried per docs/api/bolt/spec.md:500-502"),
            "{ok}"
        );
        assert!(ok.contains("excused: 1 field(s)"), "{ok}");
        // HTTP carries no Neo4j code: the known divergence names its ticket.
        let ok = two(Surface::Http, failure(Some("42N06"), None)).expect("excused");
        assert!(
            ok.contains("http Neo4jCode c - known divergence REL8-4428"),
            "{ok}"
        );
        // Nothing excused: the count line says zero.
        let none = two(Surface::Bolt, failure(Some("42N06"), Some(SYNTAX))).expect("agrees");
        assert!(none.contains("excused: 0 field(s)"), "{none}");
    }

    #[test]
    fn a_carried_code_that_is_flipped_or_missing_stays_red() {
        // (a) a flipped Neo4j code on Bolt, which carries it.
        let flipped = two(
            Surface::Bolt,
            failure(None, Some("Neo.ClientError.Statement.TypeError")),
        );
        assert!(flipped.unwrap_err().contains("Neo4jCode"));
        // (b) a flipped GQLSTATUS on HTTP, which carries it.
        let flipped = two(Surface::Http, failure(Some("22000"), None));
        assert!(flipped.unwrap_err().contains("GqlStatus"));
        // (c) a missing GQLSTATUS on HTTP, which carries it, is not excused.
        let missing = two(Surface::Http, failure(None, None));
        assert!(missing.unwrap_err().contains("GqlStatus"));
        // (d) a missing Neo4j code on Bolt, whose FAILURE carries it.
        let missing = two(Surface::Bolt, failure(None, None));
        let message = missing.unwrap_err();
        assert!(message.contains("Neo4jCode"), "{message}");
        remediation::assert_block(&message);
    }

    #[test]
    fn an_excused_field_never_hides_a_cell_or_message_divergence() {
        let cases = [case("c", Expected::Undecided)];
        let with_code = |text: &str| Answer {
            message: Some(text.into()),
            ..failure(None, Some(SYNTAX))
        };
        let rows_vs_failure = judge_strings(
            &cases,
            &[
                (Surface::RustApi, vec![("c".into(), one(Val::Int(1)))]),
                (Surface::Bolt, vec![("c".into(), with_code("x"))]),
            ],
        );
        assert!(rows_vs_failure.unwrap_err().contains("Kind"));
        let decided = [case(
            "c",
            Expected::Error {
                neo4j_code: SYNTAX.into(),
                message_contains: Some("42I11".into()),
            },
        )];
        let wrong_message = judge_strings(
            &decided,
            &[
                (
                    Surface::RustApi,
                    vec![("c".into(), with_code("42I11 here"))],
                ),
                (Surface::Bolt, vec![("c".into(), with_code("other"))]),
            ],
        );
        assert!(wrong_message.unwrap_err().contains("Message"));
    }
}
