//! The string-hardening case set of the cross-surface parity gate (ADR-1054):
//! the cases in `parity/strings.json`, their loader and the answer a surface
//! gives.
//!
//! A case is **decided** only by a recorded source, and its `rationale` names
//! it. Hand-written expectations are governed by ADR-1089; the
//! three kinds are:
//!
//! - `<doc path:line> - <documented semantic>`: a document in this
//!   repository decides it;
//! - `neo4j-2026.09.0 CYPHER 25 - <observation>`: the documents are silent,
//!   so the reference server under CYPHER 25 is authoritative (ADR-0002),
//!   and the committed value is what it returned for that exact input
//!   (Neo4j is never a CI dependency, only the committed values);
//! - `undecided - <what is silent>`.
//!
//! The `expected` value is never what this engine returns. Where nothing
//! decides it the case is **undecided**: it runs on every
//! surface, only cross-surface equality is asserted, and its answers are
//! printed by [`super::undecided_summary`] when the run ends. An undecided
//! case is never skipped, never allowlisted and never given a guessed value.
//!
//! A **wire-only** case (`input_wire`: bytes a Rust `&str` cannot hold, such
//! as invalid UTF-8 or a lone surrogate in a request body) is liveness-only:
//! the Rust API cannot carry it, and a wire surface's behaviour is recorded
//! as observed, never expected; the runners assert only that the server
//! stays up and still answers `RETURN 1`, and no equality is asserted.

use super::outcome::{Outcome, Surface};
use super::scenario::data_dir;
use super::val::Val;
use serde_json::Value as Json;

/// The token a statement or setup line carries where the input text goes:
/// an identifier position cannot take a parameter.
pub const INPUT_TOKEN: &str = "<<input>>";

/// A parameter value only a wire surface can carry (bytes a Rust `&str`
/// cannot hold).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WireInput {
    /// The raw bytes of the parameter string as UTF-8 bytes, hex in the file.
    Utf8(Vec<u8>),
    /// The exact text between the quotes of a JSON string in an HTTP or MCP
    /// request body, escapes included.
    JsonEscape(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    /// The parameter `$s`.
    Text(String),
    Wire(WireInput),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Expected {
    /// The one cell of the one row the statement returns.
    Value(Val),
    /// Every row the statement returns, in order (an `ORDER BY` result).
    Rows(Vec<Vec<Val>>),
    /// The statement fails with this Neo4j status code and, where the source
    /// names one (a GQLSTATUS the documents quote), a message that carries
    /// `message_contains`.
    Error {
        neo4j_code: String,
        message_contains: Option<String>,
    },
    /// The documents are silent: only cross-surface equality is asserted.
    Undecided,
}

#[derive(Clone, Debug)]
pub struct StringCase {
    pub id: String,
    pub input: Input,
    pub setup: Vec<String>,
    pub statement: String,
    pub expected: Expected,
    pub rationale: String,
    /// Another case this one must answer exactly like, on the same surface.
    pub same_as: Option<String>,
    /// An informational note that the reference server answers differently
    /// from the documented value. Validated by the loader, never read by the
    /// judge: it is the documented expectation, not an allowlist.
    pub deviation: Option<String>,
    /// Surfaces that cannot run this case, with the reason. Never dropped silently.
    pub deferred: Vec<(Surface, String)>,
}

impl StringCase {
    pub fn deferred_on(&self, surface: Surface) -> Option<&str> {
        self.deferred
            .iter()
            .find(|(deferred, _)| *deferred == surface)
            .map(|(_, reason)| reason.as_str())
    }

    /// The input text, where the case carries one.
    pub fn text(&self) -> Option<&str> {
        match &self.input {
            Input::Text(text) => Some(text),
            Input::Wire(_) => None,
        }
    }

    fn with_input(&self, line: &str) -> String {
        match &self.input {
            Input::Text(text) => line.replace(INPUT_TOKEN, text),
            Input::Wire(_) => line.to_string(),
        }
    }

    /// The statement with [`INPUT_TOKEN`] replaced by the input text.
    pub fn statement_text(&self) -> String {
        self.with_input(&self.statement)
    }

    /// The setup statements with [`INPUT_TOKEN`] replaced by the input text.
    pub fn setup_text(&self) -> Vec<String> {
        self.setup.iter().map(|s| self.with_input(s)).collect()
    }
}

/// What one surface answered to one case: the normalized outcome and, for a
/// failure, the engine's message text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    pub outcome: Outcome,
    pub message: Option<String>,
}

fn field<'a>(id: &str, case: &'a Json, key: &str) -> &'a Json {
    case.get(key)
        .unwrap_or_else(|| panic!("{id}: `{key}` is required"))
}

fn text(id: &str, json: &Json, key: &str) -> String {
    json.as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| panic!("{id}: `{key}` must be a non-empty string, got {json}"))
        .to_string()
}

fn parse_input(id: &str, case: &Json) -> Input {
    match (case.get("input"), case.get("input_wire")) {
        (Some(Json::String(s)), None) => Input::Text(s.clone()),
        (None, Some(wire)) => {
            let object = wire
                .as_object()
                .unwrap_or_else(|| panic!("{id}: `input_wire` must be an object"));
            match (
                object.get("utf8_hex"),
                object.get("json_escape"),
                object.len(),
            ) {
                (Some(hex), None, 1) => Input::Wire(WireInput::Utf8(unhex(id, hex))),
                (None, Some(escape), 1) => {
                    Input::Wire(WireInput::JsonEscape(text(id, escape, "json_escape")))
                }
                _ => panic!("{id}: `input_wire` takes exactly one of utf8_hex, json_escape"),
            }
        }
        _ => panic!("{id}: exactly one of `input` (a string) and `input_wire` is required"),
    }
}

fn unhex(id: &str, json: &Json) -> Vec<u8> {
    let hex = json
        .as_str()
        .unwrap_or_else(|| panic!("{id}: utf8_hex must be a string"));
    assert!(
        hex.len().is_multiple_of(2),
        "{id}: utf8_hex has an odd length"
    );
    (0..hex.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&hex[i..i + 2], 16)
                .unwrap_or_else(|e| panic!("{id}: utf8_hex {hex}: {e}"))
        })
        .collect()
}

fn parse_expected(id: &str, json: &Json) -> Expected {
    match json {
        Json::String(s) if s == "undecided" => Expected::Undecided,
        Json::Object(object) if object.len() == 1 => {
            if let Some(value) = object.get("value") {
                Expected::Value(Val::from_plain_json(value))
            } else if let Some(rows) = object.get("rows") {
                Expected::Rows(
                    rows.as_array()
                        .unwrap_or_else(|| panic!("{id}: `rows` must be an array"))
                        .iter()
                        .map(|row| {
                            row.as_array()
                                .unwrap_or_else(|| panic!("{id}: a row must be an array"))
                                .iter()
                                .map(Val::from_plain_json)
                                .collect()
                        })
                        .collect(),
                )
            } else if let Some(error) = object.get("error") {
                Expected::Error {
                    neo4j_code: text(id, field(id, error, "neo4j_code"), "neo4j_code"),
                    message_contains: error
                        .get("message_contains")
                        .map(|m| text(id, m, "message_contains")),
                }
            } else {
                panic!("{id}: `expected` takes `value` or `error`")
            }
        }
        other => {
            panic!("{id}: `expected` must be \"undecided\", {{value}} or {{error}}, got {other}")
        }
    }
}

/// The prefix of a rationale whose value is what the reference server
/// returned (ADR-0002), under the dialect the gate pins.
pub const NEO4J_RATIONALE: &str = "neo4j-2026.09.0 CYPHER 25 - ";

/// A decided rationale cites a document line or the reference server's
/// observation; an undecided one says nothing decides it. Anything else is
/// refused: a decided value with no source is a guess.
fn check_rationale(id: &str, expected: &Expected, rationale: &str) {
    let doc_cited = || {
        rationale.split_once(" - ").is_some_and(|(doc, rest)| {
            let line = doc.rsplit_once(':').map(|(_, n)| n);
            doc.starts_with("docs/")
                && !rest.is_empty()
                && line.is_some_and(|n| n.starts_with(|c: char| c.is_ascii_digit()))
        })
    };
    let observed = || {
        rationale
            .strip_prefix(NEO4J_RATIONALE)
            .is_some_and(|rest| !rest.trim().is_empty())
    };
    match expected {
        Expected::Undecided => assert!(
            rationale.starts_with("undecided - "),
            "{id}: an undecided case's rationale starts `undecided - `, got `{rationale}`"
        ),
        Expected::Value(_) | Expected::Rows(_) | Expected::Error { .. } => assert!(
            doc_cited() || observed(),
            "{id}: a decided case's rationale is `<doc path:line> - <documented semantic>` or `{NEO4J_RATIONALE}<observation>`, got `{rationale}`"
        ),
    }
}

/// Every key a case may carry; an unknown one is a typo that would
/// otherwise be silently ignored.
const CASE_KEYS: [&str; 10] = [
    "id",
    "input",
    "input_wire",
    "setup",
    "statement",
    "expected",
    "rationale",
    "deferred",
    "same_as",
    "deviation",
];

/// The fewest cases the committed set may hold: a set that shrank, or came
/// back empty, would let every runner go green on nothing.
const MIN_CASES: usize = 175;

pub fn load_string_cases() -> Vec<StringCase> {
    let path = data_dir().join("strings.json");
    let source =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let doc: Json =
        serde_json::from_str(&source).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()));
    let cases = parse_cases(&doc);
    assert!(
        cases.len() >= MIN_CASES,
        "the string case set holds {} cases, fewer than the {MIN_CASES} it must keep",
        cases.len()
    );
    cases
}

fn parse_cases(doc: &Json) -> Vec<StringCase> {
    let cases: Vec<StringCase> = doc["cases"]
        .as_array()
        .expect("`cases` array")
        .iter()
        .map(|case| {
            let id = text("<case>", field("<case>", case, "id"), "id");
            for key in case.as_object().expect("a case is an object").keys() {
                assert!(
                    CASE_KEYS.contains(&key.as_str()),
                    "{id}: unknown key `{key}` (a case carries only {CASE_KEYS:?})"
                );
            }
            let strings = |key: &str| -> Vec<String> {
                case.get(key).map_or_else(Vec::new, |list| {
                    list.as_array()
                        .unwrap_or_else(|| panic!("{id}: `{key}` must be an array"))
                        .iter()
                        .map(|s| {
                            s.as_str()
                                .unwrap_or_else(|| panic!("{id}: `{key}` holds a non-string"))
                                .to_string()
                        })
                        .collect()
                })
            };
            let input = parse_input(&id, case);
            let expected = parse_expected(&id, field(&id, case, "expected"));
            let rationale = text(&id, field(&id, case, "rationale"), "rationale");
            check_rationale(&id, &expected, &rationale);
            let deferred: Vec<(Surface, String)> =
                case.get("deferred").map_or_else(Vec::new, |d| {
                    d.as_object()
                        .unwrap_or_else(|| panic!("{id}: `deferred` must be an object"))
                        .iter()
                        .map(|(name, reason)| {
                            let surface = Surface::from_name(name).unwrap_or_else(|| {
                                panic!("{id}: deferred names unknown surface {name}")
                            });
                            (surface, text(&id, reason, "deferred reason"))
                        })
                        .collect()
                });
            let statement = text(&id, field(&id, case, "statement"), "statement");
            let setup = strings("setup");
            if matches!(input, Input::Wire(_)) {
                assert!(
                    !statement.contains(INPUT_TOKEN)
                        && !setup.iter().any(|s| s.contains(INPUT_TOKEN)),
                    "{id}: a wire input is a parameter only, `{INPUT_TOKEN}` needs a text input"
                );
                assert!(
                    deferred.iter().any(|(s, _)| *s == Surface::RustApi),
                    "{id}: a wire input cannot reach the embedded API; defer `rust` with the reason"
                );
                assert!(
                    expected == Expected::Undecided,
                    "{id}: a wire input has no documented value; it is undecided"
                );
            }
            StringCase {
                same_as: case.get("same_as").map(|s| text(&id, s, "same_as")),
                deviation: case.get("deviation").map(|d| text(&id, d, "deviation")),
                id,
                input,
                setup,
                statement,
                expected,
                rationale,
                deferred,
            }
        })
        .collect();
    let mut ids: Vec<&str> = cases.iter().map(|c| c.id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), cases.len(), "string case ids must be unique");
    for case in &cases {
        if let Some(other) = &case.same_as {
            assert!(
                cases.iter().any(|c| &c.id == other && c.id != case.id),
                "{}: same_as names an unknown case {other}",
                case.id
            );
        }
    }
    cases
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn one(extra: Json) -> Json {
        let mut case = json!({
            "id": "c", "input": "x", "statement": "RETURN $s AS r",
            "expected": "undecided", "rationale": "undecided - the docs are silent on x"
        });
        for (k, v) in extra.as_object().unwrap() {
            case[k] = v.clone();
        }
        json!({"cases": [case]})
    }

    fn refused(doc: Json) -> bool {
        std::panic::catch_unwind(|| parse_cases(&doc)).is_err()
    }

    #[test]
    fn the_committed_case_set_loads_and_every_decided_case_cites_a_document_line() {
        let cases = load_string_cases();
        assert!(cases.len() > 50);
        for case in &cases {
            if case.expected != Expected::Undecided {
                assert!(
                    case.rationale.starts_with("docs/")
                        || case.rationale.starts_with(NEO4J_RATIONALE),
                    "{}",
                    case.id
                );
            }
        }
        let decided = cases
            .iter()
            .filter(|c| c.expected != Expected::Undecided)
            .count();
        assert!(decided > 0 && decided < cases.len());
    }

    #[test]
    fn every_cited_document_line_exists_in_the_repository() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for case in load_string_cases() {
            let Some((doc, _)) = case.rationale.split_once(" - ") else {
                continue;
            };
            if !doc.starts_with("docs/") {
                continue;
            }
            let (path, lines) = doc.rsplit_once(':').expect("path:line");
            let (first, last) = lines.split_once('-').unwrap_or((lines, lines));
            let first: usize = first.parse().expect("a first line number");
            let last: usize = last.parse().expect("a last line number");
            let body = std::fs::read_to_string(root.join(path))
                .unwrap_or_else(|e| panic!("{}: cites {path}: {e}", case.id));
            assert!(
                first >= 1 && first <= last && last <= body.lines().count(),
                "{}: {doc} is not a line range inside the file",
                case.id
            );
            let passage: String = body
                .lines()
                .skip(first - 1)
                .take(last - first + 1)
                .collect::<Vec<_>>()
                .join(" ");
            let flat = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
            if let Expected::Error {
                message_contains: Some(pinned),
                ..
            } = &case.expected
            {
                assert!(
                    flat(&passage).contains(&flat(pinned)),
                    "{}: the pinned message {pinned:?} is not in the cited passage {doc}",
                    case.id
                );
            }
        }
    }

    #[test]
    fn a_guess_is_refused_a_decided_case_without_a_citation_never_loads() {
        let decided =
            |rationale: &str| one(json!({"expected": {"value": 1}, "rationale": rationale}));
        assert!(!refused(decided("docs/reference/x.md:3 - it is one")));
        for bad in [
            "the engine returns 1",
            "docs/reference/x.md - no line",
            "docs/reference/x.md:3 - ",
            "src/lib.rs:3 - not a doc",
            "undecided - but decided",
        ] {
            assert!(refused(decided(bad)), "loaded: {bad}");
        }
        assert!(refused(one(
            json!({"rationale": "docs/a.md:1 - cited but undecided"})
        )));
    }

    #[test]
    fn a_deviation_note_is_carried_and_changes_nothing_about_the_expectation() {
        let doc = one(json!({
            "expected": {"value": 1},
            "rationale": "docs/a.md:1 - one",
            "deviation": "Neo4j 2026.09.0 CYPHER 25 answers 2"
        }));
        let case = &parse_cases(&doc)[0];
        assert_eq!(
            case.deviation.as_deref(),
            Some("Neo4j 2026.09.0 CYPHER 25 answers 2")
        );
        assert_eq!(case.expected, Expected::Value(Val::Int(1)));
    }

    #[test]
    fn a_case_with_an_unknown_key_is_refused_by_name_not_ignored() {
        assert_eq!(parse_cases(&one(json!({}))).len(), 1);
        let typo = one(json!({"rational": "a misspelled key"}));
        let payload =
            std::panic::catch_unwind(|| parse_cases(&typo)).expect_err("a misspelled key loaded");
        let message = payload
            .downcast_ref::<String>()
            .cloned()
            .unwrap_or_default();
        assert!(message.contains("unknown key `rational`"), "{message}");
    }

    #[test]
    fn a_reference_server_observation_is_a_source_only_in_its_exact_form() {
        let decided =
            |rationale: &str| one(json!({"expected": {"value": "SS"}, "rationale": rationale}));
        assert!(!refused(decided(
            "neo4j-2026.09.0 CYPHER 25 - toUpper of U+00DF returned \"SS\""
        )));
        let rows = one(json!({
            "expected": {"rows": [["a"], ["b"]]},
            "rationale": "neo4j-2026.09.0 CYPHER 25 - ordered a then b"
        }));
        assert_eq!(
            parse_cases(&rows)[0].expected,
            Expected::Rows(vec![vec![Val::Str("a".into())], vec![Val::Str("b".into())]])
        );
        for bad in [
            "neo4j-2026.09.0 CYPHER 25 - ",
            "neo4j-2026.09.0 CYPHER 25 -",
            "neo4j-2025.01.0 CYPHER 25 - other version",
            "neo4j-2026.09.0 CYPHER 5 - other dialect",
            "neo4j said so",
            "Neo4j-2026.09.0 CYPHER 25 - case",
        ] {
            assert!(refused(decided(bad)), "loaded: {bad}");
        }
        assert!(refused(one(json!({
            "rationale": "neo4j-2026.09.0 CYPHER 25 - observed but undecided"
        }))));
    }

    #[test]
    fn a_malformed_case_is_refused_never_loaded_as_less() {
        assert!(!refused(one(json!({}))));
        for bad in [
            json!({"input": 3}),
            json!({"expected": "decided"}),
            json!({"expected": {"value": 1, "error": {}}}),
            json!({"expected": {"error": {"message_contains": "x"}}, "rationale": "docs/a.md:1 - e"}),
            json!({"expected": {"error": {"neo4j_code": "X", "message_contains": 3}}, "rationale": "docs/a.md:1 - e"}),
            json!({"input_wire": {"utf8_hex": "c3"}}),
            json!({"deferred": {"nosuch": "why"}}),
            json!({"deferred": {"http": ""}}),
            json!({"same_as": "missing"}),
            json!({"deviation": ""}),
            json!({"deviation": 3}),
            json!({"same_as": "c"}),
        ] {
            assert!(refused(one(bad.clone())), "loaded: {bad}");
        }
        let both = json!({"cases": [
            {"id": "a", "input": "x", "statement": "s", "expected": "undecided", "rationale": "undecided - x"},
            {"id": "a", "input": "x", "statement": "s", "expected": "undecided", "rationale": "undecided - x"}]});
        assert!(refused(both));
    }

    #[test]
    fn a_wire_input_must_defer_the_rust_api_and_never_has_a_decided_value() {
        let wire = |extra: Json| {
            let mut case = json!({
                "id": "w", "input_wire": {"utf8_hex": "eda080"}, "statement": "RETURN $s AS r",
                "expected": "undecided", "rationale": "undecided - x",
                "deferred": {"rust": "a &str is valid UTF-8"}
            });
            for (k, v) in extra.as_object().unwrap() {
                case[k] = v.clone();
            }
            json!({"cases": [case]})
        };
        let loaded = parse_cases(&wire(json!({})));
        assert_eq!(
            loaded[0].input,
            Input::Wire(WireInput::Utf8(vec![0xed, 0xa0, 0x80]))
        );
        assert!(refused(wire(json!({"deferred": {"http": "why"}}))));
        assert!(refused(wire(
            json!({"statement": "RETURN '<<input>>' AS r"})
        )));
        assert!(refused(wire(
            json!({"expected": {"value": 1}, "rationale": "docs/a.md:1 - x"})
        )));
    }

    #[test]
    fn the_input_token_is_replaced_in_the_statement_and_the_setup() {
        let doc = one(json!({
            "input": "a``b", "statement": "MATCH (n:`<<input>>`) RETURN n",
            "setup": ["CREATE (:`<<input>>`)"]
        }));
        let case = &parse_cases(&doc)[0];
        assert_eq!(case.statement_text(), "MATCH (n:`a``b`) RETURN n");
        assert_eq!(case.setup_text(), vec!["CREATE (:`a``b`)"]);
        assert_eq!(case.text(), Some("a``b"));
    }
}
