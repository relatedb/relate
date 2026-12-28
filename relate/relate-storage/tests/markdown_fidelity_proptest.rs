#![forbid(unsafe_code)]

#[path = "markdown_fidelity/model.rs"]
mod model;
mod proptest_support;
#[path = "markdown_fidelity/strategies.rs"]
mod strategies;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use proptest::prelude::*;
use relate_core::{PropertyMap, Value};
use relate_engine_api::RedoOp;
use relate_executor::Graph;
use relate_markdown::{is_reserved_view_file_name, sanitize_name_path};
use relate_storage::{
    atomic_write, checkpoint_with_lsn, memory_store_with_codec, open_store, parse_uri_with_options,
    read_to_vec, CodecOpenConfig, MarkdownBodyProperties, MemoryVfs, SnapshotCodecKind,
    StoreTarget, Vfs, Wal,
};
use relate_test_support::vfs_snapshot::{clone_vfs, snapshot_data_files};
use relate_test_support::vfs_walk::walk_vfs;

use model::{MarkdownScenario, VaultModel, CUSTOM_BODIES_SPEC, FULL_ONTOLOGY};
use strategies::{scenario_strategy, scenario_with_cut};

fn apply_commits(commits: &[Vec<RedoOp>]) -> Graph {
    let graph = Graph::default();
    graph.set_next_node_id(1);
    graph.set_next_rel_id(1);
    for (idx, ops) in commits.iter().enumerate() {
        graph
            .apply_redo(ops.clone(), idx as u64 + 1)
            .expect("reference apply_redo");
    }
    graph
}

fn store_over(vfs: &Arc<MemoryVfs>) -> StoreTarget {
    StoreTarget::from_vfs_with_codec(Arc::clone(vfs) as _, SnapshotCodecKind::Markdown)
        .expect("markdown store target")
}

fn apply_custom_bodies(store: StoreTarget) -> StoreTarget {
    store
        .with_codec_config(CodecOpenConfig::MarkdownBodies(
            MarkdownBodyProperties::parse(CUSTOM_BODIES_SPEC).expect("body spec"),
        ))
        .expect("install body config")
}

fn assert_vector_sidecar_separation(vfs: &dyn Vfs, graph: &Graph) {
    let ts = graph.commit_ts();
    let alpha_has_embedding = graph.all_node_ids_at(ts).into_iter().any(|id| {
        graph.node_at(id, ts).is_some_and(|n| {
            n.labels().iter().min().map(String::as_str) == Some("Alpha")
                && n.properties().contains_key("embedding")
        })
    });
    for path in walk_vfs(vfs, "") {
        if path.starts_with("Alpha/")
            && path.ends_with(".md")
            && !path
                .rsplit('/')
                .next()
                .is_some_and(is_reserved_view_file_name)
        {
            let text = String::from_utf8(read_to_vec(vfs, &path).expect("read md")).expect("utf8");
            assert!(
                !text.contains("\nembedding:"),
                "vector-indexed property leaked into markdown frontmatter of {path}: {text}"
            );
        }
    }
    if alpha_has_embedding {
        let manifest_bytes =
            read_to_vec(vfs, SnapshotCodecKind::Markdown.checkpoint_image()).expect("manifest");
        let manifest: serde_json::Value =
            serde_json::from_slice(&manifest_bytes).expect("manifest json");
        let embeddings = manifest
            .get("embeddings")
            .and_then(|v| v.as_object())
            .expect("sidecar embeddings object");
        assert!(
            !embeddings.is_empty(),
            "expected sidecar embeddings to hold Alpha.embedding"
        );
    }
}

fn assert_views_present(vfs: &dyn Vfs, graph: &Graph) {
    assert!(vfs.exists("index.md").expect("index.md exists"));
    assert!(vfs.exists("log.md").expect("log.md exists"));
    let ts = graph.commit_ts();
    let mut primary_labels = BTreeSet::new();
    for id in graph.all_node_ids_at(ts) {
        if let Some(node) = graph.node_at(id, ts) {
            if let Some(primary) = node.labels().iter().min() {
                primary_labels.insert(primary.clone());
            }
        }
    }
    for label in primary_labels {
        let path = format!("{label}/index.md");
        assert!(
            vfs.exists(&path).expect("label index exists"),
            "missing {path}"
        );
    }
}

struct CutReplay {
    store: StoreTarget,
    recovered: Graph,
    wal: Wal,
    expected: Graph,
}

fn assert_cut_replay(
    open_fresh: &dyn Fn() -> StoreTarget,
    scenario: &MarkdownScenario,
    commits: &[Vec<RedoOp>],
    cut: usize,
) -> CutReplay {
    let mut store = open_fresh();
    if scenario.custom_bodies {
        store = apply_custom_bodies(store);
    }
    if scenario.with_ontology {
        atomic_write(&*store.vfs(), "ontology.yaml", FULL_ONTOLOGY.as_bytes())
            .expect("write ontology");
    }
    let (_graph, mut wal) = open_store::<Graph>(&store).expect("initial open");
    for (idx, ops) in commits.iter().enumerate() {
        wal.append_commit(idx as u64 + 1, ops)
            .expect("append commit");
    }

    let cut_graph = apply_commits(&commits[..cut]);
    checkpoint_with_lsn(&store, &cut_graph, cut as u64, None).expect("checkpoint at cut");
    assert_views_present(&*store.vfs(), &cut_graph);
    if scenario.with_vector_index {
        assert_vector_sidecar_separation(&*store.vfs(), &cut_graph);
    }
    drop(wal);
    drop(store);

    let reopen_store = open_fresh();
    let (recovered, wal) = open_store::<Graph>(&reopen_store).expect("reopen after cut");
    let expected = apply_commits(commits);
    assert_eq!(
        proptest_support::state_json(&recovered),
        proptest_support::state_json(&expected),
        "WAL+checkpoint joint replay diverged at cut {cut}"
    );
    CutReplay {
        store: reopen_store,
        recovered,
        wal,
        expected,
    }
}

fn assert_full_cycle(
    open_fresh: &dyn Fn() -> StoreTarget,
    scenario: &MarkdownScenario,
    commits: &[Vec<RedoOp>],
    cut: usize,
) {
    let CutReplay {
        store: reopen_store,
        recovered,
        mut wal,
        expected,
    } = assert_cut_replay(open_fresh, scenario, commits, cut);

    wal.rotate().expect("rotate");
    let (pin, _) = wal.checkpoint_pin();
    checkpoint_with_lsn(&reopen_store, &recovered, pin, None).expect("checkpoint at tip");
    wal.recycle(pin).expect("recycle");
    assert_views_present(&*reopen_store.vfs(), &recovered);
    if scenario.with_vector_index {
        assert_vector_sidecar_separation(&*reopen_store.vfs(), &recovered);
    }
    drop(wal);
    drop(reopen_store);

    let tip_store = open_fresh();
    let (reloaded, mut tip_wal) = open_store::<Graph>(&tip_store).expect("reopen at tip");
    assert_eq!(
        proptest_support::state_json(&reloaded),
        proptest_support::state_json(&expected),
        "tip checkpoint reload diverged"
    );

    checkpoint_with_lsn(&tip_store, &reloaded, tip_wal.lsn, None).expect("first noop checkpoint");
    let files_after_first_noop = snapshot_data_files(&*tip_store.vfs());
    checkpoint_with_lsn(&tip_store, &reloaded, tip_wal.lsn, None).expect("second noop checkpoint");
    assert_eq!(
        snapshot_data_files(&*tip_store.vfs()),
        files_after_first_noop,
        "second noop checkpoint mutated files or views"
    );
    tip_wal.sync().expect("sync");
}

fn check_incremental_vs_full_parity(scenario: &MarkdownScenario, commits: &[Vec<RedoOp>]) {
    if commits.is_empty() {
        return;
    }
    let vfs_inc = Arc::new(MemoryVfs::new());
    if scenario.with_ontology {
        atomic_write(&*vfs_inc, "ontology.yaml", FULL_ONTOLOGY.as_bytes()).expect("ontology");
    }
    let mut target_inc = store_over(&vfs_inc);
    if scenario.custom_bodies {
        target_inc = apply_custom_bodies(target_inc);
    }
    let (graph_inc, mut wal_inc) = open_store::<Graph>(&target_inc).expect("open inc");
    checkpoint_with_lsn(&target_inc, &graph_inc, 0, None).expect("initial inc checkpoint");

    let vfs_full = clone_vfs(&*vfs_inc);
    let init_full = store_over(&vfs_full);
    let (graph_full, mut wal_full) = open_store::<Graph>(&init_full).expect("open full");
    drop(init_full);

    for (idx, ops) in commits.iter().enumerate() {
        let ts = idx as u64 + 1;
        graph_inc
            .apply_redo(ops.clone(), ts)
            .expect("inc apply_redo");
        graph_full
            .apply_redo(ops.clone(), ts)
            .expect("full apply_redo");
        wal_inc.append_commit(ts, ops).expect("inc wal");
        wal_full.append_commit(ts, ops).expect("full wal");

        checkpoint_with_lsn(&target_inc, &graph_inc, wal_inc.lsn, None).expect("inc checkpoint");

        let fresh_full = store_over(&vfs_full);
        checkpoint_with_lsn(&fresh_full, &graph_full, wal_full.lsn, None).expect("full checkpoint");

        assert_eq!(
            snapshot_data_files(&*vfs_inc),
            snapshot_data_files(&*vfs_full),
            "step {idx}: incremental checkpoint files diverged from full checkpoint"
        );
        if scenario.with_vector_index {
            assert_vector_sidecar_separation(&*vfs_inc, &graph_inc);
        }

        let reopen_inc = store_over(&vfs_inc);
        let (reloaded_inc, _) = open_store::<Graph>(&reopen_inc).expect("load inc");
        let reopen_full = store_over(&vfs_full);
        let (reloaded_full, _) = open_store::<Graph>(&reopen_full).expect("load full");
        let expected = proptest_support::state_json(&graph_inc);
        assert_eq!(proptest_support::state_json(&reloaded_inc), expected);
        assert_eq!(proptest_support::state_json(&reloaded_full), expected);
    }
}

proptest! {
    #![proptest_config(proptest_support::config())]

    #[test]
    fn inv_dur_1_markdown_checkpoint_reload_and_wal_joint_replay_memory_and_native(
        (scenario, cut) in scenario_with_cut()
    ) {
        let commits = VaultModel::compile_scenario(&scenario);
        prop_assume!(!commits.is_empty());
        let cut = cut.min(commits.len());

        let mem_vfs = Arc::new(MemoryVfs::new());
        assert_full_cycle(&|| store_over(&mem_vfs), &scenario, &commits, cut);

        let dir = tempfile::tempdir().expect("tempdir");
        let uri = dir.path().to_str().expect("utf8 tempdir").to_string();
        let _ = assert_cut_replay(
            &|| {
                parse_uri_with_options(&uri, None, Some(SnapshotCodecKind::Markdown))
                    .expect("native target")
            },
            &scenario,
            &commits,
            cut,
        );
    }

    #[test]
    fn inv_dur_1_markdown_incremental_vs_full_checkpoint_parity(scenario in scenario_strategy()) {
        let commits = VaultModel::compile_scenario(&scenario);
        prop_assume!(!commits.is_empty());
        check_incremental_vs_full_parity(&scenario, &commits);
    }
}

#[test]
fn inv_dur_1_markdown_set_semantics_short_links_and_stubs() {
    let store = memory_store_with_codec(SnapshotCodecKind::Markdown).expect("mem store");
    let vfs = store.vfs();
    atomic_write(
        &*vfs,
        "Person/Ada.md",
        b"---\ntype: Person\nname: Ada\nrecords:\n  - target: \"https://example.com/grace\"\n    note: plain\nKNOWS:\n  - \"[[Grace]]\"\n  - \"[[Person/GRACE]]\"\n  - target: \"[[Person/Grace]]\"\n    since: 1833\n  - target: \"[[Person/Grace]]\"\n    since: 1842\n  - \"[[Place/Nowhere]]\"\n---\n\nAnalytical pioneer.\n",
    )
    .expect("write Ada");
    atomic_write(
        &*vfs,
        "Person/Grace.md",
        b"---\ntype: Person\nname: Grace\n---\n\nCompiler pioneer.\n",
    )
    .expect("write Grace");
    atomic_write(&*vfs, "index.md", b"# Stale hand edit\n").expect("write stale index");
    atomic_write(&*vfs, "log.md", b"# Stale hand log\n").expect("write stale log");

    let (graph, mut wal) = open_store::<Graph>(&store).expect("open vault");
    assert_eq!(graph.all_node_ids().len(), 3);
    assert_eq!(graph.all_rel_ids().len(), 4);

    let find_by_name = |name: &str| {
        graph
            .all_node_ids()
            .into_iter()
            .find(|id| {
                graph
                    .node(*id)
                    .and_then(|n| n.properties().get("name").cloned())
                    == Some(Value::String(name.into()))
            })
            .unwrap_or_else(|| panic!("{name} node"))
    };

    let ada_id = find_by_name("Ada");
    assert!(graph
        .node(ada_id)
        .expect("Ada")
        .properties()
        .contains_key("records"));

    checkpoint_with_lsn(&store, &graph, wal.lsn, None).expect("checkpoint valid parallel rels");
    assert!(vfs.exists("Place/Nowhere.md").expect("stub materialized"));
    let regenerated_index =
        String::from_utf8(read_to_vec(&*vfs, "index.md").expect("read index")).expect("utf8");
    assert!(regenerated_index.contains("Person"));
    assert!(!regenerated_index.contains("Stale hand edit"));

    let (reloaded, _) = open_store::<Graph>(&store).expect("reload");
    assert_eq!(
        proptest_support::state_json(&reloaded),
        proptest_support::state_json(&graph)
    );

    let grace_id = find_by_name("Grace");
    let dup_rel = graph.next_rel_id();
    let ts = graph.commit_ts() + 1;
    graph
        .apply_redo(
            vec![RedoOp::CreateRel {
                id: dup_rel,
                start: ada_id,
                end: grace_id,
                rel_type: "KNOWS".to_string(),
                properties: PropertyMap::share(BTreeMap::from([(
                    "since".to_string(),
                    Value::Int(1833),
                )])),
            }],
            ts,
        )
        .expect("apply dup rel");
    let err = checkpoint_with_lsn(&store, &graph, wal.lsn + 1, None)
        .expect_err("duplicate parallel rel must be refused");
    assert!(
        err.to_string().contains("same properties"),
        "unexpected refusal: {err}"
    );
    wal.sync().expect("sync");
}

#[test]
fn inv_dur_1_markdown_all_sanitizer_characters_and_nested_multilabel_round_trip() {
    let changed: Vec<char> = (0u8..128)
        .map(char::from)
        .filter(|c| {
            let sample = format!("n{c}e");
            sanitize_name_path(&sample).is_ok_and(|stem| stem != sample)
        })
        .collect();
    assert!(!changed.is_empty());

    let dir = tempfile::tempdir().expect("tempdir");
    let uri = dir.path().to_str().expect("utf8");
    let store =
        parse_uri_with_options(uri, None, Some(SnapshotCodecKind::Markdown)).expect("native store");
    atomic_write(&*store.vfs(), "ontology.yaml", FULL_ONTOLOGY.as_bytes()).expect("ontology");

    let graph = Graph::default();
    graph.set_next_node_id(1);
    graph.set_next_rel_id(1);
    let mut ops = Vec::new();
    for (id, (idx, ch)) in (1i64..).zip(changed.iter().enumerate()) {
        let leaf = format!("c{idx}{ch}x");
        let nested = if idx % 2 == 0 {
            format!("grp{idx}/{leaf}")
        } else {
            leaf.clone()
        };
        ops.push(RedoOp::CreateNode {
            id,
            labels: vec!["Alpha".to_string(), "Beta".to_string()].into(),
            properties: PropertyMap::share(BTreeMap::from([
                ("name".to_string(), Value::String(nested.clone().into())),
                ("slug".to_string(), Value::String(nested.into())),
            ])),
        });
    }
    graph.apply_redo(ops, 1).expect("apply sanitizer nodes");
    checkpoint_with_lsn(&store, &graph, 1, None).expect("checkpoint sanitizer nodes");
    drop(store);

    let fresh =
        parse_uri_with_options(uri, None, Some(SnapshotCodecKind::Markdown)).expect("reopen store");
    let (reloaded, _) = open_store::<Graph>(&fresh).expect("reload sanitizer nodes");
    assert_eq!(
        proptest_support::state_json(&reloaded),
        proptest_support::state_json(&graph)
    );
}
