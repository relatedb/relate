//! Round-trip, history, expiration and torn-publication tests for the Iceberg
//! codec (ADR-0829). The reference for every round trip is the same graph
//! reloaded through the JSON codec, as the experimental codecs' tests do.

use std::sync::Arc;

use relate_core::{Node, Value};
use relate_executor::Graph;
use relate_test_support::graph::{props, signature};

use super::expire::expire_snapshots;
use super::{data_files_at, dump_in_chunks, metadata, read_prior, NODES_DIR};
use crate::checkpoint::checkpoint_with_lsn;
use crate::codec::experimental_tests::{json_reference, rich};
use crate::snapshot::{get_object, put_object};
use crate::{load, memory_store_with_codec, SnapshotCodecKind, StoreTarget};

/// `count` people, with ids 1 through `count`. Each checkpoint of this graph
/// adds the people it holds, so the snapshot at LSN `n` holds `n` nodes.
fn people(count: i64) -> Graph {
    let graph = Graph::default();
    for id in 1..=count {
        graph
            .load_checkpoint_node(Node {
                id,
                labels: Arc::new(vec!["Person".into()]),
                properties: props(vec![("n", Value::Int(id))]),
            })
            .unwrap();
    }
    graph.set_next_node_id(count + 1);
    graph.set_next_rel_id(1);
    graph.set_commit_ts(1);
    graph
}

fn store() -> StoreTarget {
    memory_store_with_codec(SnapshotCodecKind::Iceberg).unwrap()
}

/// The object names under one directory of the store.
fn names_in(store: &StoreTarget, dir: &str) -> Vec<String> {
    let mut names = store.vfs.list_dir(dir).unwrap();
    names.sort();
    names
}

#[test]
fn iceberg_roundtrips_every_row_and_property_type() {
    let graph = rich();
    let store = store();
    checkpoint_with_lsn(&store, &graph, 1, None).unwrap();
    let reloaded: Graph = load(&store).unwrap();
    assert_eq!(signature(&reloaded), signature(&graph));
    assert_eq!(signature(&reloaded), json_reference());
}

#[test]
fn every_checkpoint_stays_in_the_history_and_time_travels_by_lsn() {
    let store = store();
    for lsn in 1..=3 {
        checkpoint_with_lsn(&store, &people(lsn as i64), lsn, None).unwrap();
    }
    let prior = read_prior(&store, NODES_DIR).unwrap().unwrap();
    assert_eq!(metadata::snapshots(&prior.doc).unwrap().len(), 3);
    // The snapshot at LSN 1 still names its own one-row data file.
    let first = data_files_at(&store, NODES_DIR, 1).unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].record_count, 1);
    // The newest checkpoint is what a plain load returns.
    let loaded: Graph = load(&store).unwrap();
    assert_eq!(signature(&loaded), signature(&people(3)));
}

#[test]
fn expiration_keeps_the_newest_snapshot_and_removes_what_only_dropped_ones_reached() {
    let store = store();
    for lsn in 1..=3 {
        checkpoint_with_lsn(&store, &people(lsn as i64), lsn, None).unwrap();
    }
    assert_eq!(names_in(&store, "iceberg/nodes/data").len(), 3);

    expire_snapshots(&store, 1).unwrap();

    let prior = read_prior(&store, NODES_DIR).unwrap().unwrap();
    assert_eq!(metadata::snapshots(&prior.doc).unwrap().len(), 1);
    assert_eq!(names_in(&store, "iceberg/nodes/data").len(), 1);
    // The version hint, the newest metadata version, one manifest list and
    // one manifest: nothing the dropped snapshots alone reached.
    assert_eq!(names_in(&store, "iceberg/nodes/metadata").len(), 4);
    // The retained snapshot still loads; the dropped one is gone.
    let loaded: Graph = load(&store).unwrap();
    assert_eq!(signature(&loaded), signature(&people(3)));
    assert!(data_files_at(&store, NODES_DIR, 1).is_err());
}

#[test]
fn expiration_refuses_to_keep_nothing() {
    let store = store();
    checkpoint_with_lsn(&store, &people(1), 1, None).unwrap();
    assert!(expire_snapshots(&store, 0).is_err());
}

#[test]
fn a_torn_publication_loads_the_checkpoint_the_envelope_names() {
    let store = store();
    checkpoint_with_lsn(&store, &people(1), 1, None).unwrap();
    let envelope = get_object(&store, crate::snapshot::MANIFEST_JSON).unwrap();
    let pointer = get_object(&store, crate::codec::GRAPH_ICEBERG_META).unwrap();

    // The second checkpoint advances both tables, then the process dies before
    // the pointer and the envelope publish. Put back what the envelope named.
    checkpoint_with_lsn(&store, &people(2), 2, None).unwrap();
    put_object(&store, crate::snapshot::MANIFEST_JSON, &envelope).unwrap();
    put_object(&store, crate::codec::GRAPH_ICEBERG_META, &pointer).unwrap();

    let loaded: Graph = load(&store).unwrap();
    assert_eq!(signature(&loaded), signature(&people(1)));
}

#[test]
fn a_pointer_naming_another_checkpoint_is_refused() {
    let store = store();
    checkpoint_with_lsn(&store, &people(1), 1, None).unwrap();
    let pointer = get_object(&store, crate::codec::GRAPH_ICEBERG_META).unwrap();
    let text = String::from_utf8(pointer)
        .unwrap()
        .replace("\"checkpoint_lsn\":1", "\"checkpoint_lsn\":9");
    put_object(&store, crate::codec::GRAPH_ICEBERG_META, text.as_bytes()).unwrap();
    assert!(load::<Graph>(&store).is_err());
}

#[test]
fn a_damaged_version_hint_is_refused_not_treated_as_absent() {
    let store = store();
    checkpoint_with_lsn(&store, &people(1), 1, None).unwrap();
    put_object(
        &store,
        "iceberg/nodes/metadata/version-hint.text",
        b"not a version",
    )
    .unwrap();
    assert!(load::<Graph>(&store).is_err());
}

#[test]
fn a_metadata_path_outside_its_table_is_refused_at_load() {
    let store = store();
    checkpoint_with_lsn(&store, &people(1), 1, None).unwrap();
    let prior = read_prior(&store, NODES_DIR).unwrap().unwrap();
    // Point the snapshot's manifest list at the envelope: a plant the load must
    // refuse before reading it.
    let text = prior
        .doc
        .to_string()
        .replace("iceberg/nodes/metadata/snap-", "manifest.json/../snap-");
    put_object(&store, &prior.file, text.as_bytes()).unwrap();
    assert!(load::<Graph>(&store).is_err());
}

#[test]
fn a_table_split_across_data_files_loads_whole() {
    let graph = people(5);
    let store = store();
    let cut =
        crate::CheckpointCut::take(&graph, 1, graph.commit_ts(), None, crate::Rewrite::Coalesce)
            .unwrap();
    dump_in_chunks(&store, &cut, 2).unwrap();
    // Five rows in chunks of two: three data files for the node table.
    assert_eq!(data_files_at(&store, NODES_DIR, 1).unwrap().len(), 3);
    let loaded: Graph = load(&store).unwrap();
    assert_eq!(signature(&loaded), signature(&graph));
}

#[test]
fn a_zero_row_chunk_is_refused() {
    let graph = people(1);
    let store = store();
    let cut =
        crate::CheckpointCut::take(&graph, 1, graph.commit_ts(), None, crate::Rewrite::Coalesce)
            .unwrap();
    assert!(dump_in_chunks(&store, &cut, 0).is_err());
}

#[test]
fn an_empty_graph_checkpoints_and_reloads_empty() {
    let store = store();
    checkpoint_with_lsn(&store, &people(0), 1, None).unwrap();
    assert!(data_files_at(&store, NODES_DIR, 1).unwrap().is_empty());
    let loaded: Graph = load(&store).unwrap();
    assert_eq!(signature(&loaded), signature(&people(0)));
}

#[test]
fn an_ontology_checkpoint_reopens_current_with_its_document() {
    let store = store();
    checkpoint_with_lsn(&store, &rich(), 1, Some("(:Person {name: 'Ada'})")).unwrap();
    let loaded = super::load_with_checkpoint_lsn::<Graph>(&store).unwrap();
    assert!(
        matches!(loaded.marker, crate::version::SnapshotMarker::Current),
        "an ontology-bearing iceberg store must reopen as Current, got {:?}",
        loaded.marker
    );
    assert_eq!(loaded.ontology.as_deref(), Some("(:Person {name: 'Ada'})"));
}
