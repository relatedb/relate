//! Integration tests exercising the repository's committed `docs/ontology.yaml`
//! tools over MCP in read-only vault mode, including standalone `ontology-tools`
//! opt-in without `ontology` (ADR-0912).

use std::sync::Arc;

use relate::{Database, OpenOptions, PreviewFeature, PreviewFeatures};
use relate_mcp::OntologyToolsMode;
use serde_json::json;

use super::{both_previews, call_json, call_text, listed_names, read_only_shared_server};

/// Build a throwaway markdown vault carrying the repository's committed
/// `docs/ontology.yaml` beside two controlled fixture ADRs and open it
/// read-only with `preview`.
fn open_fixture_vault(preview: PreviewFeatures) -> (tempfile::TempDir, Arc<Database>) {
    relate::test_opts::assert_preview_unset();
    let docs_ontology =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/ontology.yaml");
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(&docs_ontology, dir.path().join("ontology.yaml")).unwrap();
    let adr_dir = dir.path().join("adr");
    std::fs::create_dir_all(&adr_dir).unwrap();
    std::fs::write(
        adr_dir.join("0001-ontology-base.md"),
        "---\ntype: adr\narea: engine\ndate: 2025-01-01\nname: 0001-ontology-base\nstatus: superseded\ntags:\n  - ontology\ntitle: Ontology document base\n---\nBase decision.\n",
    )
    .unwrap();
    std::fs::write(
        adr_dir.join("0002-mcp-tools.md"),
        "---\ntype: adr\narea: surface\ndate: 2026-01-01\nname: 0002-mcp-tools\nstatus: accepted\ntags:\n  - mcp\n  - ontology\ntitle: MCP ontology tools\nREFERENCES:\n  - \"[[adr/0001-ontology-base]]\"\nSUPERSEDES:\n  - \"[[adr/0001-ontology-base]]\"\n---\nSupersedes base.\n",
    )
    .unwrap();
    let db = Arc::new(
        Database::open_with(
            dir.path().to_str().expect("utf-8 fixture vault path"),
            OpenOptions {
                mode: relate::OpenMode::ReadOnly,
                preview,
                ..OpenOptions::default()
            },
        )
        .expect("fixture vault with repo docs/ontology.yaml opens read-only"),
    );
    (dir, db)
}

#[test]
fn ontology_tools_alone_lists_catalog_without_get_ontology() {
    let (_dir, db) =
        open_fixture_vault(PreviewFeatures::none().with_feature(PreviewFeature::OntologyTools));

    let list_server = read_only_shared_server(&db, None);
    let names = listed_names(&list_server);
    assert!(
        !names.iter().any(|n| n == "get_ontology"),
        "get_ontology must stay hidden without ontology preview: {names:?}"
    );
    assert!(
        names.iter().any(|n| n == "search_adrs"),
        "catalog tools must be listed under ontology-tools alone: {names:?}"
    );
    assert!(call_text(&list_server, "get_ontology", json!({})).is_err());
}

#[test]
fn ontology_tools_alone_search_mode_exposes_search_tools_without_get_ontology() {
    let (_dir, db) =
        open_fixture_vault(PreviewFeatures::none().with_feature(PreviewFeature::OntologyTools));

    let search_server = read_only_shared_server(&db, Some(OntologyToolsMode::Search));
    let search_names = listed_names(&search_server);
    assert!(search_names.iter().any(|n| n == "search_tools"));
    assert!(!search_names.iter().any(|n| n == "get_ontology"));
}

#[test]
fn repo_docs_ontology_tools_list_and_run_readonly_via_mcp() {
    let (_dir, db) = open_fixture_vault(both_previews());
    let list_server = read_only_shared_server(&db, Some(OntologyToolsMode::List));
    let names = listed_names(&list_server);
    for expected in [
        "get_ontology",
        "search_adrs",
        "adrs_by_area_and_status",
        "adr__by_tag",
        "adr__citations",
        "supersedes__chain",
    ] {
        assert!(
            names.iter().any(|n| n == expected),
            "expected {expected} in {names:?}"
        );
    }

    let search_env = call_json(
        &list_server,
        "search_adrs",
        json!({"query": "ontology", "limit": 5}),
    );
    assert_eq!(search_env["rows"].as_array().unwrap().len(), 2);

    let single_row_cases = [
        (
            "adrs_by_area_and_status",
            json!({"area": "surface", "status": "accepted"}),
            "name",
            json!("0002-mcp-tools"),
        ),
        (
            "adr__by_tag",
            json!({"tag": "mcp"}),
            "name",
            json!("0002-mcp-tools"),
        ),
        (
            "adr__citations",
            json!({"name": "0002-mcp-tools"}),
            "references",
            json!(["0001-ontology-base"]),
        ),
        (
            "supersedes__chain",
            json!({"name": "0001-ontology-base"}),
            "superseded_by",
            json!("0002-mcp-tools"),
        ),
    ];
    for (tool, args, field, expected) in single_row_cases {
        let env = call_json(&list_server, tool, args);
        assert_eq!(env["rows"][0][field], expected, "{tool}");
    }
}

#[test]
fn repo_docs_ontology_tools_discover_and_run_in_search_mode() {
    let (_dir, db) = open_fixture_vault(both_previews());
    let search_server = read_only_shared_server(&db, Some(OntologyToolsMode::Search));
    let found_json = call_json(
        &search_server,
        "search_tools",
        json!({"query": "citations", "scope": "node"}),
    );
    assert_eq!(found_json["tools"][0]["name"], json!("adr__citations"));
    let run_env = call_json(
        &search_server,
        "run_read_tool",
        json!({"name": "adr__citations", "arguments": {"name": "0002-mcp-tools"}}),
    );
    assert_eq!(
        run_env["rows"][0]["references"],
        json!(["0001-ontology-base"])
    );
}
