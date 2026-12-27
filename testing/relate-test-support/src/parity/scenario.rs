//! The scenario set and the committed reference (ADR-1054).
//!
//! Both live in `testing/relate-test-support/parity/`, read by every runner and never copied.
//! The reference is generated from the Rust API only: the Rust runner
//! compares it with the live answers and, only when asked, rewrites it.

use super::outcome::{Outcome, Surface};
use serde_json::{json, Value as Json};
use std::path::PathBuf;

/// The variable that makes the Rust runner rewrite the reference from the
/// live Rust API instead of failing on a stale file.
pub const REGENERATE_ENV: &str = "PARITY_REGENERATE";

#[derive(Clone, Debug)]
pub struct Scenario {
    pub id: String,
    pub setup: Vec<String>,
    pub statement: String,
    /// `$name` bindings as plain JSON: null, bool, integer, string, or a list of those.
    pub parameters: Vec<(String, Json)>,
    /// Surfaces that cannot run this scenario, with the reason. Never dropped silently.
    pub deferred: Vec<(Surface, String)>,
}

impl Scenario {
    pub fn deferred_on(&self, surface: Surface) -> Option<&str> {
        self.deferred
            .iter()
            .find(|(deferred, _)| *deferred == surface)
            .map(|(_, reason)| reason.as_str())
    }
}

pub fn data_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("parity")
}

fn read(name: &str) -> Json {
    let path = data_dir().join(name);
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

fn strings(id: &str, key: &str, json: Option<&Json>) -> Vec<String> {
    let Some(json) = json else { return Vec::new() };
    json.as_array()
        .unwrap_or_else(|| panic!("{id}: `{key}` must be an array of strings, got {json}"))
        .iter()
        .map(|s| {
            s.as_str()
                .unwrap_or_else(|| panic!("{id}: `{key}` holds a non-string {s}"))
                .to_string()
        })
        .collect()
}

fn object<'a>(id: &str, key: &str, json: Option<&'a Json>) -> Vec<(&'a String, &'a Json)> {
    let Some(json) = json else { return Vec::new() };
    json.as_object()
        .unwrap_or_else(|| panic!("{id}: `{key}` must be an object, got {json}"))
        .iter()
        .collect()
}

pub fn load_scenarios() -> Vec<Scenario> {
    parse_scenarios(&read("scenarios.json"))
}

fn parse_scenarios(doc: &Json) -> Vec<Scenario> {
    let list = doc["scenarios"].as_array().expect("scenarios array");
    let scenarios: Vec<Scenario> = list
        .iter()
        .map(|s| {
            let id = s["id"].as_str().expect("id").to_string();
            Scenario {
                setup: strings(&id, "setup", s.get("setup")),
                statement: s["statement"]
                    .as_str()
                    .unwrap_or_else(|| panic!("{id}: statement"))
                    .to_string(),
                parameters: object(&id, "parameters", s.get("parameters"))
                    .into_iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
                deferred: object(&id, "deferred", s.get("deferred"))
                    .into_iter()
                    .map(|(name, reason)| {
                        let surface = Surface::from_name(name).unwrap_or_else(|| {
                            panic!("{id}: deferred names unknown surface {name}")
                        });
                        let reason = reason
                            .as_str()
                            .filter(|r| !r.is_empty())
                            .unwrap_or_else(|| panic!("{id}: deferral on {name} needs a reason"));
                        (surface, reason.to_string())
                    })
                    .collect(),
                id,
            }
        })
        .collect();
    let mut ids: Vec<&str> = scenarios.iter().map(|s| s.id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), scenarios.len(), "scenario ids must be unique");
    scenarios
}

pub fn load_reference() -> Vec<(String, Outcome)> {
    let doc = read("reference.json");
    doc["outcomes"]
        .as_object()
        .expect("outcomes object")
        .iter()
        .map(|(id, o)| {
            (
                id.clone(),
                Outcome::from_json(o).unwrap_or_else(|e| panic!("{id}: {e}")),
            )
        })
        .collect()
}

/// The reference for one scenario; a scenario without one is a gap in the
/// file, named by the regeneration hint.
pub fn reference_for<'a>(reference: &'a [(String, Outcome)], id: &str) -> &'a Outcome {
    reference
        .iter()
        .find(|(rid, _)| rid == id)
        .map(|(_, o)| o)
        .unwrap_or_else(|| {
            panic!("no reference for scenario {id}: run the Rust runner with {REGENERATE_ENV}=1")
        })
}

fn render(outcomes: &[(String, Outcome)]) -> String {
    let map: serde_json::Map<String, Json> = outcomes
        .iter()
        .map(|(id, o)| (id.clone(), o.to_json()))
        .collect();
    let doc = json!({
        "comment": "Generated from the Rust API by the parity Rust runner; never edit by hand and never regenerate to make another surface pass (ADR-1054).",
        "outcomes": map,
    });
    let mut text = serde_json::to_string_pretty(&doc).expect("render");
    text.push('\n');
    text
}

/// `None` when the file on disk is what the live answers render to;
/// otherwise the message naming the scenarios that differ and the one
/// regeneration command.
fn stale_message(have: &str, want: &str) -> Option<String> {
    if have == want {
        return None;
    }
    let have_doc: Json =
        serde_json::from_str(have).unwrap_or_else(|e| json!({"unparseable": e.to_string()}));
    let want_doc: Json = serde_json::from_str(want).expect("rendered json");
    let mut ids: Vec<&str> = want_doc["outcomes"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(id, o)| have_doc["outcomes"].get(id.as_str()) != Some(*o))
        .map(|(id, _)| id.as_str())
        .collect();
    ids.extend(
        have_doc["outcomes"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(id, _)| id.as_str())
            .filter(|id| want_doc["outcomes"].get(*id).is_none()),
    );
    Some(format!(
        "testing/relate-test-support/parity/reference.json is stale: the live Rust API answers differ for {ids:?} (or the scenario set changed). \
         The reference comes from the Rust API only: if the engine's answer changed on purpose, regenerate with \
         `{REGENERATE_ENV}=1 cargo test -p relate --test integration parity` and review the diff; \
         never regenerate to make another surface pass"
    ))
}

/// Called by the Rust runner with the live Rust-API answers, in scenario
/// order. Rewrites the file under [`REGENERATE_ENV`]; otherwise a stale file
/// is an error naming the regeneration command.
pub fn check_reference(live: &[(String, Outcome)]) -> Result<(), String> {
    let path = data_dir().join("reference.json");
    let want = render(live);
    if std::env::var_os(REGENERATE_ENV).is_some() {
        std::fs::write(&path, &want).map_err(|e| format!("write {}: {e}", path.display()))?;
        return Ok(());
    }
    let have = std::fs::read_to_string(&path).map_err(|e| {
        format!(
            "read {}: {e} (regenerate with {REGENERATE_ENV}=1)",
            path.display()
        )
    })?;
    stale_message(&have, &want).map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parity::{Rows, Val};

    fn one(id: &str, n: i64) -> Vec<(String, Outcome)> {
        vec![(
            id.to_string(),
            Outcome::Rows(Rows {
                columns: vec!["n".into()],
                rows: vec![vec![Val::Int(n)]],
                query_type: Some("r".into()),
                namespace: Some("neo4j".into()),
                counters: None,
                notifications: None,
            }),
        )]
    }

    #[test]
    fn a_stale_reference_is_red_and_names_the_scenario_and_the_command() {
        let want = render(&one("a", 1));
        assert_eq!(stale_message(&want, &want), None);
        let message = stale_message(&render(&one("a", 2)), &want).expect("stale");
        assert!(
            message.contains("\"a\"") && message.contains(REGENERATE_ENV),
            "{message}"
        );
        // A scenario removed from the set, and one added to it, are stale too.
        assert!(stale_message(&render(&one("b", 1)), &want)
            .unwrap()
            .contains("\"a\""));
        assert!(stale_message(&want, &render(&one("b", 1)))
            .unwrap()
            .contains("\"b\""));
        assert!(stale_message("", &want).is_some());
    }

    fn parse(text: &str) -> Vec<Scenario> {
        parse_scenarios(&serde_json::from_str(text).unwrap())
    }

    #[test]
    fn a_malformed_scenario_is_refused_never_loaded_as_less() {
        let ok =
            parse(r#"{"scenarios":[{"id":"a","statement":"RETURN 1","deferred":{"http":"why"}}]}"#);
        assert_eq!(ok[0].deferred_on(Surface::Http), Some("why"));
        for bad in [
            r#"{"scenarios":[{"id":"a","statement":"x","setup":"CREATE ()"}]}"#,
            r#"{"scenarios":[{"id":"a","statement":"x","deferred":["http"]}]}"#,
            r#"{"scenarios":[{"id":"a","statement":"x","deferred":{"nosuch":"why"}}]}"#,
            r#"{"scenarios":[{"id":"a","statement":"x","deferred":{"http":""}}]}"#,
            r#"{"scenarios":[{"id":"a","statement":"x","parameters":[1]}]}"#,
            r#"{"scenarios":[{"id":"a","statement":"x"},{"id":"a","statement":"y"}]}"#,
        ] {
            let result = std::panic::catch_unwind(|| parse(bad));
            assert!(result.is_err(), "loaded: {bad}");
        }
    }

    #[test]
    fn the_committed_scenario_set_loads_with_unique_ids_and_a_reference_for_each() {
        let reference = load_reference();
        for scenario in load_scenarios() {
            reference_for(&reference, &scenario.id);
        }
    }
}
