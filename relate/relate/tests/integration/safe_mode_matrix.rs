//! Safe mode, statement by statement (ADR-0477, ADR-0849): a checked-in
//! matrix of statements with the outcome each must have, and an invariance
//! check over a sample of upstream scenarios — every statement safe mode
//! admits answers exactly as it does with safe mode off.
//!
//! The matrix (`fixtures/safe_mode/matrix.tsv`) pins three outcomes:
//! `refuse` (a `SafeModeViolation`, while safe mode off runs the statement),
//! `allow` (admitted, same answer as safe mode off), and `bypass` (admitted
//! although it writes the whole store; REL8-4074). The `bypass` list only
//! shrinks: a row that starts being refused must change to `refuse`, and the
//! count may not grow.
//!
//! `make safe-invariance` runs the same harness over the full corpora.

use relate::Database;
use relate_test_support::safe_invariance::{
    answer, classify, open, parse_scenarios, refusal_rule, run_all, Failure, Outcome, Rule, Tally,
};

const MATRIX: &str = include_str!("../fixtures/safe_mode/matrix.tsv");
const SAMPLE: &str = include_str!("../fixtures/safe_mode/sample.jsonl");

/// How many `bypass` rows the matrix may hold: ADR-1009 resolved all 49
/// whole-store-write bypasses (43 refused, 6 allowed by design).
const MAX_BYPASS_ROWS: usize = 0;

/// What a red matrix row tells whoever hit it (ADR-1009): a change in what
/// safe mode refuses or admits is a decision, not a test to adjust.
const FIX: &str = "\nWhy it is a rule: ADR-1009: safe mode refuses exactly the listed statements and changes no answer it admits.\nHow to fix: if the engine now admits a refused statement (or refuses an admitted one), fix the rule so the matrix row holds; change a row only with the ADR (ADR-0477) that moves the rule. The bypass list is closed: never add a bypass row.\nEscalate when: the rule itself should change: ask the human driver.\nAll gates: docs/testing/verification-gates.md";

/// The setup statements of a matrix group.
fn setup(group: &str) -> &'static [&'static str] {
    match group {
        "base" => &[
            "CREATE (:P {name:'a'})-[:R]->(:P {name:'b'})",
            "CREATE (:Q {k:1})",
        ],
        "uniq" => &[
            "CREATE CONSTRAINT c1 FOR (n:P) REQUIRE n.name IS UNIQUE",
            "CREATE CONSTRAINT c2 FOR (n:K) REQUIRE (n.a, n.b) IS NODE KEY",
            "CREATE (:P {name:'a', other:1}), (:P {name:'b'}), (:K {a:1,b:2}), (:K {a:1,b:3})",
        ],
        other => panic!("matrix group `{other}` has no setup"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expect {
    Refuse,
    Allow,
    Bypass,
}

/// The third column: one of the engine's guardrails, or the unique-key
/// exemption that bounds a read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Subject {
    Guardrail(Rule),
    UniqueKey,
}

struct Row {
    group: String,
    expect: Expect,
    subject: Subject,
    steps: Vec<String>,
}

fn rows() -> Vec<Row> {
    MATRIX
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .map(|line| {
            let cells: Vec<&str> = line.split('\t').collect();
            assert_eq!(cells.len(), 4, "matrix row: {line}");
            Row {
                group: cells[0].to_string(),
                expect: match cells[1] {
                    "refuse" => Expect::Refuse,
                    "allow" => Expect::Allow,
                    "bypass" => Expect::Bypass,
                    other => panic!("unknown expectation `{other}`: {line}"),
                },
                subject: match cells[2] {
                    "label" => Subject::Guardrail(Rule::LabelLessNode),
                    "unbounded" => Subject::Guardrail(Rule::UnboundedRead),
                    "wholestore" => Subject::Guardrail(Rule::WholeStoreWrite),
                    "unique-key" => Subject::UniqueKey,
                    other => panic!("unknown rule `{other}`: {line}"),
                },
                steps: cells[3].split(" ;; ").map(str::to_string).collect(),
            }
        })
        .collect()
}

fn open_group(safe_mode: bool, group: &str) -> Database {
    let db = open(safe_mode);
    let mut conn = db.connect().expect("connect");
    for statement in setup(group) {
        conn.query(statement)
            .unwrap_or_else(|e| panic!("setup `{statement}` (safe {safe_mode}): {e}"));
    }
    db
}

#[test]
fn every_matrix_statement_has_its_pinned_outcome() {
    let table = rows();
    assert!(table.len() > 250, "the matrix lost rows: {}", table.len());
    let subjects = Rule::ALL
        .into_iter()
        .map(Subject::Guardrail)
        .chain([Subject::UniqueKey]);
    for subject in subjects {
        assert!(
            table
                .iter()
                .any(|r| r.subject == subject && r.expect == Expect::Refuse),
            "no refusing row for {subject:?}"
        );
    }
    let mut bypass = 0;
    for row in &table {
        let (safe, plain) = (open_group(true, &row.group), open_group(false, &row.group));
        let (mut on, mut off) = (safe.connect().unwrap(), plain.connect().unwrap());
        let (last, head) = row.steps.split_last().expect("a step");
        for step in head {
            assert_eq!(
                answer(&mut on, step),
                answer(&mut off, step),
                "setup step `{step}` of `{last}` differs{FIX}"
            );
        }
        let (a_on, a_off) = (answer(&mut on, last), answer(&mut off, last));
        let shown = row.steps.join(" ;; ");
        match row.expect {
            Expect::Refuse => {
                let err =
                    a_on.expect_err(&format!("`{shown}` is now admitted: update the row{FIX}"));
                let Failure::Error(text) = &err else {
                    panic!("`{shown}` panicked the engine");
                };
                // The guardrail that refused must be the one the row names;
                // a statement the unique-key exemption fails to bound is
                // refused by the unbounded-read rule.
                let named = match row.subject {
                    Subject::Guardrail(rule) => rule,
                    Subject::UniqueKey => Rule::UnboundedRead,
                };
                assert_eq!(
                    refusal_rule(text),
                    Some(named),
                    "`{shown}` is refused by another rule than its row names: {text}{FIX}"
                );
                assert!(
                    a_off.is_ok(),
                    "`{shown}` must run with safe mode off: {a_off:?}{FIX}"
                );
            }
            Expect::Allow => assert_eq!(a_on, a_off, "`{shown}` answers differently{FIX}"),
            Expect::Bypass => {
                bypass += 1;
                assert!(
                    a_on.is_ok() && a_on == a_off,
                    "`{shown}` is no longer admitted: change the row to `refuse` (REL8-4074): {a_on:?}{FIX}"
                );
            }
        }
    }
    assert_eq!(
        bypass, MAX_BYPASS_ROWS,
        "{bypass} bypass rows: expected {MAX_BYPASS_ROWS} (the bypass list is closed){FIX}"
    );
}

/// The sample covers every rule, and no admitted statement answers
/// differently with safe mode on.
#[test]
fn safe_mode_changes_no_answer_it_admits() {
    let scenarios = parse_scenarios(SAMPLE);
    assert_eq!(scenarios.len(), 400);
    let tally = run_all(&scenarios, 4);
    let report = tally.report();
    assert!(
        tally.diffs.is_empty(),
        "safe mode changed an answer:\n{report}"
    );
    for rule in Rule::ALL {
        assert!(
            tally.refused.get(&rule).copied().unwrap_or(0) > 0,
            "the sample no longer exercises {rule:?}:\n{report}"
        );
    }
    assert_eq!(
        tally.panicked, 0,
        "the engine panicked on a sample statement:\n{report}"
    );
    assert!(tally.same > 200, "the sample runs too little:\n{report}");
}

#[test]
fn a_red_row_says_what_to_do() {
    for part in ["Why it is a rule:", "How to fix:", "Escalate when:"] {
        assert!(FIX.contains(part), "{part}");
    }
}

/// The invariance checker's own seeded proof (ADR-0477, ADR-0849): the
/// answers a run would see if safe mode changed a result, fed to the
/// classifier directly, no engine source touched. A recorded run that
/// rewrote `DISTINCT` in the engine produced exactly these shapes.
mod a_seeded_difference_reads_red {
    use super::*;

    fn ok(s: &str) -> Result<String, Failure> {
        Ok(s.to_string())
    }

    fn judged(
        off: &Result<String, Failure>,
        on: &Result<String, Failure>,
        off_again: &Result<String, Failure>,
    ) -> Outcome {
        classify(
            "f :: s [0]",
            "UNWIND [1, 1, 2] AS x RETURN DISTINCT x",
            off,
            on,
            off_again,
        )
    }

    #[test]
    fn equal_answers_agree_and_a_changed_answer_is_a_diff() {
        let (two, three) = (ok("[1, 2]"), ok("[1, 1, 2]"));
        assert_eq!(judged(&two, &two, &two), Outcome::Same);
        let Outcome::Diff(diff) = judged(&two, &three, &two) else {
            panic!("a stable safe-off answer that safe mode changed must be a Diff");
        };
        assert_eq!(diff.scenario, "f :: s [0]");
        assert_eq!(
            (diff.off.as_str(), diff.on.as_str()),
            ("Ok(\"[1, 2]\")", "Ok(\"[1, 1, 2]\")")
        );
    }

    #[test]
    fn a_changed_error_is_a_diff_not_an_agreement() {
        let err = |m: &str| Err(Failure::Error(m.to_string()));
        let off = ok("[1]");
        assert!(matches!(judged(&off, &err("boom"), &off), Outcome::Diff(_)));
        assert_eq!(
            judged(&err("boom"), &err("boom"), &err("boom")),
            Outcome::SameError
        );
    }

    #[test]
    fn a_panic_in_one_mode_only_is_a_diff() {
        let off = ok("[1]");
        assert!(matches!(
            judged(&off, &Err(Failure::Panic), &off),
            Outcome::Diff(_)
        ));
        assert!(matches!(
            judged(&Err(Failure::Panic), &off, &Err(Failure::Panic)),
            Outcome::Diff(_)
        ));
        assert_eq!(
            judged(&Err(Failure::Panic), &Err(Failure::Panic), &off),
            Outcome::Panicked
        );
    }

    /// An answer the safe-off store cannot repeat is the blind spot the
    /// report counts: never a failure, and never read as `Same`.
    #[test]
    fn an_answer_the_safe_off_store_cannot_repeat_is_unstable_not_same() {
        assert_eq!(
            judged(&ok("[1]"), &ok("[2]"), &ok("[3]")),
            Outcome::Unstable
        );
    }

    #[test]
    fn a_difference_reaches_the_count_the_exit_status_reads() {
        let mut tally = Tally::default();
        tally.add(vec![judged(&ok("[1, 2]"), &ok("[1, 1, 2]"), &ok("[1, 2]"))]);
        assert_eq!(tally.diffs.len(), 1);
        assert!(tally.report().contains("DIFFERENT 1"), "{}", tally.report());
    }
}
