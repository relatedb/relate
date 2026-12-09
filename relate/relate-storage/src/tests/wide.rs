//! The wide-column part encoding as the Parquet codec's checkpoint
//! format (ADR-0553): every Parquet checkpoint writes wide parts, a
//! fresh store starts wide, and a legacy-encoded store upgrades at its
//! next checkpoint — never the reverse.

use super::*;

#[cfg(parquet_codec)]
fn write_legacy_node_shard_store(
    uri: &std::path::Path,
    format_version: u32,
    nodes: impl IntoIterator<
        Item = (
            Vec<String>,
            std::collections::BTreeMap<String, relate_core::Value>,
        ),
    >,
) {
    let target = parse_uri(uri.to_str().unwrap()).unwrap();
    let (wv, prefix) = target.wal_vfs();
    let mut wal = Wal::open(wv, prefix, 0).unwrap();
    let graph = Graph::default();
    let ts = commit_nodes(&graph, &mut wal, nodes);
    let ids = graph.all_node_ids_at(ts);
    let bytes = crate::codec::parquet::nodes_parquet_ids(&graph, ts, &ids).unwrap();
    let count = ids.len() as i64;
    let part = node_part(0, count, ids.len() as u64, bytes.len() as u64);
    let path = part.path.clone();
    let mut manifest = bare_manifest(
        format_version,
        graph.next_node_id(),
        graph.next_rel_id(),
        wal.lsn,
        ts,
    );
    manifest.node_parts = vec![part];
    snapshot::put_object(
        &target,
        crate::snapshot::MANIFEST_JSON,
        &serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    snapshot::put_object(&target, &path, &bytes).unwrap();
}

/// A v3 store for the upgrade test (ADR-0553): six Person nodes —
/// `name` and `age` on all, `rare` on the first only (one row in six:
/// below the promotion share, residual) — under one legacy-shaped node
/// part, the pre-wide encoder's bytes published as the manifest's only
/// part.
#[cfg(parquet_codec)]
fn legacy_v3_shard_store(uri: &std::path::Path) {
    let nodes = (0..6i64).map(|i| {
        let mut props = std::collections::BTreeMap::from([
            (
                "name".to_owned(),
                relate_core::Value::String(format!("n{i}").into()),
            ),
            ("age".to_owned(), relate_core::Value::Int(20 + i)),
        ]);
        if i == 0 {
            props.insert("rare".to_owned(), relate_core::Value::Bool(true));
        }
        (vec!["Person".to_owned()], props)
    });
    write_legacy_node_shard_store(uri, crate::version::manifest::CURRENT_VERSION, nodes);
}

/// ADR-0553: the wide-column encoding is the Parquet codec's checkpoint
/// format. A v3 store is readable as is — no migration on open, v3 stays
/// classified current — but its first checkpoint re-encodes every part
/// wide and publishes a v5 manifest, which then keeps the store wide.
#[cfg(parquet_codec)]
#[test]
fn a_legacy_store_upgrades_wide_at_its_next_checkpoint_and_sticks() {
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().join("upgrade");
    legacy_v3_shard_store(&uri);
    {
        // The open is a plain one: no knob to set, and no migration.
        let target = parse_uri(uri.to_str().unwrap()).unwrap();
        let OpenedStore {
            store: ReadonlyStore {
                graph: opened, wal, ..
            },
            report,
        } = crate::open_store_with_report::<Graph>(
            &target,
            relate_core::Error::WAL_PAYLOAD_CAP_BYTES,
        )
        .unwrap();
        assert!(
            report.migrations.migration().is_none(),
            "a current v3 store does not migrate: {:?}",
            report.migrations
        );
        assert_eq!(opened.live_node_count(), 6);
        checkpoint_with_lsn(&target, &opened, wal.lsn, None).unwrap();
        let manifest = on_disk_manifest(&target);
        assert_eq!(
            manifest.format_version,
            crate::version::manifest::WIDE_VERSION
        );
        let [part] = &manifest.node_parts[..] else {
            panic!("one wide part: {manifest:?}");
        };
        let columns = crate::codec::parquet::previous_shard_columns(
            target.vfs(),
            &part.path,
            crate::snapshot::Kind::Node,
            part.id_lo..part.id_hi,
        )
        .unwrap();
        let keys: Vec<&str> = columns.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(keys, ["age", "name"], "the promoted keys in key order");
        assert_eq!(
            opened.node(0).unwrap().unwrap().properties.get("rare"),
            Some(&relate_core::Value::Bool(true)),
            "the unpromoted key survives through the residual column"
        );
        drop((opened, wal));
    }

    // The upgraded store stays wide — the next checkpoint keeps its parts
    // as is.
    {
        let target = parse_uri(uri.to_str().unwrap()).unwrap();
        let OpenedStore {
            store: ReadonlyStore {
                graph: opened, wal, ..
            },
            report,
        } = crate::open_store_with_report::<Graph>(
            &target,
            relate_core::Error::WAL_PAYLOAD_CAP_BYTES,
        )
        .unwrap();
        assert!(
            report.migrations.migration().is_none(),
            "{:?}",
            report.migrations
        );
        let before = on_disk_manifest(&target).node_parts[0].path.clone();
        checkpoint_with_lsn(&target, &opened, wal.lsn, None).unwrap();
        let manifest = on_disk_manifest(&target);
        assert_eq!(
            manifest.format_version,
            crate::version::manifest::WIDE_VERSION
        );
        assert_eq!(manifest.node_parts[0].path, before, "kept as is");
        assert_eq!(opened.live_node_count(), 6);
    }
}

/// The full property map of node `i`, sorted pairs, for row-survival
/// asserts.
#[cfg(parquet_codec)]
fn node_properties(opened: &Graph, i: i64) -> Vec<(String, relate_core::Value)> {
    opened
        .node(i)
        .unwrap()
        .unwrap()
        .properties
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// ADR-0534: a wide checkpoint that copies clean rows out of a previous
/// wide part — the carried columns, the per-row reroute of a
/// type-conflicting value into the residual column, the merge of the
/// newly encoded rows' keys — preserves every property of every row:
/// the copied rows through their columns, the dirty rows through their
/// re-encode.
#[cfg(parquet_codec)]
#[test]
fn a_wide_checkpoint_copies_clean_rows_and_keeps_every_property() {
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().join("wide");
    legacy_v3_shard_store(&uri);
    let before: Vec<Vec<(String, relate_core::Value)>>;
    {
        let target = parse_uri(uri.to_str().unwrap()).unwrap();
        let OpenedStore {
            store:
                ReadonlyStore {
                    graph: opened,
                    mut wal,
                    ..
                },
            ..
        } = crate::open_store_with_report::<Graph>(
            &target,
            relate_core::Error::WAL_PAYLOAD_CAP_BYTES,
        )
        .unwrap();
        checkpoint_with_lsn(&target, &opened, wal.lsn, None).unwrap();
        // The next checkpoint copies the clean rows: only nodes 1 and 2
        // are dirty — node 1's `age` turns String (the carried Int
        // column reroutes it to the residual per row), node 2 gains a
        // key.
        opened.begin_write().unwrap();
        opened
            .set_property_node(1, "age", relate_core::Value::String("old".into()))
            .unwrap();
        opened
            .set_property_node(2, "joined", relate_core::Value::Int(2026))
            .unwrap();
        let ops = opened.take_redo();
        let ts = opened.pending_commit_ts();
        opened.abort_write().unwrap();
        wal.append_commit(ts, &ops).unwrap();
        opened.apply_redo(ops, ts).unwrap();
        // The live state every row must still carry after the next
        // checkpoint — copied and encoded alike.
        before = (0..6).map(|i| node_properties(&opened, i)).collect();
        checkpoint_with_lsn(&target, &opened, wal.lsn, None).unwrap();
    }

    // Reopened, every row carries exactly the properties it had before
    // the copying checkpoint.
    let target = parse_uri(uri.to_str().unwrap()).unwrap();
    let OpenedStore {
        store: ReadonlyStore { graph: opened, .. },
        ..
    } = crate::open_store_with_report::<Graph>(&target, relate_core::Error::WAL_PAYLOAD_CAP_BYTES)
        .unwrap();
    let after: Vec<Vec<(String, relate_core::Value)>> =
        (0..6).map(|i| node_properties(&opened, i)).collect();
    assert_eq!(after, before, "every row keeps every property");
}

/// ADR-0818: a v7 wide store holding packed base64 vectors in the residual
/// JSON column opens cleanly, migrates to v9 on writable open, promotes the
/// uniform vector key to a `FixedSizeList` column, and preserves every bit.
#[cfg(parquet_codec)]
#[test]
fn a_v7_residual_vector_store_migrates_to_v9_and_promotes_vector_columns() {
    use crate::codec::parquet::{ColumnType, VectorColumn};
    use relate_core::{Value, VectorCoordKind};
    use relate_model::{VectorCoords, VectorFamily};

    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().join("v7-vectors");
    let vec_val = |i: i64| {
        Value::vector(
            VectorCoordKind::Float32,
            VectorCoords::from_f32(vec![i as f32 * 0.5, -1.25, 3.0]),
        )
    };
    let expected = |i: i64| (i != 3).then(|| vec_val(i));
    {
        // Build a v7 store whose vector property lives only in residual JSON
        // (encoded with no promoted vector columns, manifest version 7).
        let nodes = (0..6i64).map(|i| {
            let mut props = std::collections::BTreeMap::from([("id".to_owned(), Value::Int(i))]);
            if let Some(v) = expected(i) {
                props.insert("emb".to_owned(), v);
            }
            (vec!["Doc".to_owned()], props)
        });
        write_legacy_node_shard_store(&uri, 7, nodes);
    }

    // Writable open detects legacy v7, migrates in place to v9, and promotes
    // `emb` to a FixedSizeList<Float32, 3> column.
    {
        let target = parse_uri(uri.to_str().unwrap()).unwrap();
        let OpenedStore {
            store: ReadonlyStore { graph: opened, .. },
            report,
        } = crate::open_store_with_report::<Graph>(
            &target,
            relate_core::Error::WAL_PAYLOAD_CAP_BYTES,
        )
        .unwrap();
        assert_eq!(
            report.migrations.migration(),
            Some((
                crate::version::Subsystem::Manifest,
                7,
                u64::from(crate::version::manifest::WIDE_VERSION),
            )),
            "v7 migrates to v9: {:?}",
            report.migrations
        );
        let manifest = on_disk_manifest(&target);
        assert_eq!(
            manifest.format_version,
            crate::version::manifest::WIDE_VERSION
        );
        let [part] = &manifest.node_parts[..] else {
            panic!("expected one migrated node part: {manifest:?}");
        };
        let cols = crate::codec::parquet::previous_shard_columns(
            target.vfs(),
            &part.path,
            crate::snapshot::Kind::Node,
            part.id_lo..part.id_hi,
        )
        .unwrap();
        assert_eq!(
            cols,
            vec![
                (
                    "emb".to_string(),
                    ColumnType::Vector(
                        VectorColumn::new(VectorCoordKind::Float32, VectorFamily::F32, 3).unwrap(),
                    ),
                ),
                ("id".to_string(), ColumnType::Int),
            ]
        );
        assert_eq!(opened.live_node_count(), 6);
    }

    // Reopen at v9: zero migrations, every vector survives bit-exact, row 3 absent.
    let target = parse_uri(uri.to_str().unwrap()).unwrap();
    let OpenedStore {
        store: ReadonlyStore {
            graph: reopened, ..
        },
        report,
    } = crate::open_store_with_report::<Graph>(&target, relate_core::Error::WAL_PAYLOAD_CAP_BYTES)
        .unwrap();
    assert!(report.migrations.migration().is_none());
    for i in 0..6i64 {
        let got = reopened
            .node(i)
            .unwrap()
            .and_then(|node| node.properties.get("emb").cloned());
        assert_eq!(got, expected(i), "row {i}");
    }
}

/// ADR-0734 point 8 with ADR-0818 vector columns: the Vortex store has no
/// promoted kind for a `FixedSizeList` vector, so the store-on loader keeps a
/// promoted vector key in the compact records instead of projecting it into
/// the store batch. The store answers the scalar keys as columns, the vector
/// reads back exactly as the store-off load, and the vector key is never one
/// of the store's carried keys.
#[cfg(feature = "vortex-store")]
#[test]
fn a_promoted_vector_key_stays_in_the_compact_records_on_a_store_on_load() {
    use crate::codec::parquet::{
        encode_wide_rows, file_ceiling, load_node_part, load_nodes, with_wide_shard_writer,
        ColumnType, Origin, VectorColumn,
    };
    use crate::snapshot::Kind;
    use relate_core::{Value, VectorCoordKind};
    use relate_model::{VectorCoords, VectorFamily};

    let vec_val = |i: i64| {
        Value::vector(
            VectorCoordKind::Float32,
            VectorCoords::from_f32(vec![i as f32 * 0.5, -1.25, 3.0]),
        )
    };
    let graph = Graph::default();
    graph.begin_write().unwrap();
    let mut ids = Vec::new();
    for i in 0..4i64 {
        let props = std::collections::BTreeMap::from([
            ("age".to_owned(), Value::Int(20 + i)),
            ("emb".to_owned(), vec_val(i)),
        ]);
        ids.push(graph.create_node(vec!["Doc".into()], props).unwrap());
    }
    graph.commit_write();
    let ts = graph.commit_ts();
    // Both keys are on every row, so the part promotes the scalar and the
    // vector as columns — the layout a store-on restore meets.
    let columns = vec![
        ("age".to_string(), ColumnType::Int),
        (
            "emb".to_string(),
            ColumnType::Vector(
                VectorColumn::new(VectorCoordKind::Float32, VectorFamily::F32, 3).unwrap(),
            ),
        ),
    ];
    let (bytes, rows) = with_wide_shard_writer(Kind::Node, &columns, file_ceiling(), |writer| {
        encode_wide_rows(writer, &graph, ts, Kind::Node, &ids, &columns)
    })
    .unwrap();
    assert_eq!(rows, ids.len(), "every row encoded");
    let bytes = bytes.to_vec();

    let off = Graph::default();
    load_nodes(&off, bytes.clone(), Origin::Part(0..i64::MAX)).unwrap();
    let on = Graph::default();
    load_node_part(&on, bytes, Origin::Part(0..i64::MAX)).unwrap();
    on.finish_restore();
    assert_eq!(on.column_source_parts(), 1, "the part was staged");

    // The store carries the scalar key as a column and leaves the vector key
    // in the compact records.
    assert_eq!(
        on.column_source_group_values(0, "age", 0).unwrap().unwrap(),
        vec![
            Value::Int(20),
            Value::Int(21),
            Value::Int(22),
            Value::Int(23)
        ]
    );
    assert!(
        on.column_source_group_values(0, "emb", 0)
            .unwrap()
            .is_none(),
        "a vector key is not a store column"
    );

    // Every row answers exactly as the store-off load, vector bit-exact.
    for &id in &ids {
        assert_eq!(
            on.node_at(id, 1).unwrap().unwrap().properties,
            off.node_at(id, 1).unwrap().unwrap().properties,
            "node {id}"
        );
        assert_eq!(
            on.node_at(id, 1).unwrap().unwrap().properties.get("emb"),
            Some(&vec_val(id)),
            "node {id} vector"
        );
    }
}
