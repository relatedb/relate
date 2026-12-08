//! EXPERIMENTAL filesystem Apache Iceberg v2 snapshot codec (ADR-0829),
//! behind the default-off `iceberg-codec` feature.
//!
//! A checkpoint of an Iceberg store is readable by Iceberg engines from its
//! directory. It writes:
//!
//! - `manifest.json`: the shared root envelope, the commit point.
//! - `graph.iceberg.json`: the payload pointer (checkpoint LSN, value
//!   encoding, next ids, ontology).
//! - `iceberg/nodes/` and `iceberg/relationships/`: two Iceberg v2 tables.
//!   Each holds `metadata/version-hint.text`, `metadata/vN.metadata.json`, Avro
//!   manifest lists and manifests under `metadata/`, and Parquet data files
//!   under `data/`.
//!
//! Each checkpoint rewrites both tables in full: a new Parquet data file, a
//! new manifest and manifest list naming only that file, and a new snapshot
//! whose summary records the LSN. Earlier snapshots stay in the metadata until
//! [`expire::expire_snapshots`] removes them.
//!
//! Publication follows the staged-payload protocol: data files and manifests
//! first, then each table's new metadata version, then each table's
//! `version-hint.text`, and last the pointer and the envelope. The envelope
//! is the commit point. A load selects, per table, the snapshot whose summary
//! records the envelope's LSN, so a table that advanced past a crash-torn
//! checkpoint resolves to the snapshot the envelope names.
//!
//! Every object is read and written through the [`Vfs`](crate::Vfs) object
//! helpers, never the host filesystem.

mod avro;
mod expire;
mod manifest;
mod metadata;
mod parquet_io;
mod schema;

#[cfg(test)]
mod tests;

use relate_core::{Error, Node, Relationship, Result};
use relate_engine_api::GraphExport;
use serde::{Deserialize, Serialize};

use super::catalog;
use super::experimental::missing_payload;
use super::model::{SnapshotContents, SnapshotRows};
use super::{
    assemble_loaded, check_payload_encoding, checkpoint_identity_mismatch, publish_staged_payload,
    read_codec_manifest, SnapshotCodecKind, StagedNames, GRAPH_ICEBERG_META,
    GRAPH_ICEBERG_META_BACKUP, GRAPH_ICEBERG_META_STAGING,
};
use crate::snapshot::{get_object, get_object_opt, object_exists, put_object, LoadedSnapshot};
use crate::StoreTarget;

/// The nodes table's directory, under the codec's `iceberg/` directory.
const NODES_DIR: &str = "iceberg/nodes";
/// The relationships table's directory.
const RELATIONSHIPS_DIR: &str = "iceberg/relationships";
/// Both tables' directories, in the order every pass visits them.
const TABLE_DIRS: [&str; 2] = [NODES_DIR, RELATIONSHIPS_DIR];
/// The two object directories every Iceberg table holds.
pub(super) const TABLE_OBJECT_DIRS: [&str; 2] = ["data", "metadata"];
/// Rows per Parquet data file: a checkpoint of a large table splits into
/// files of this many rows, each its own object within the object ceiling.
const ROWS_PER_FILE: usize = 1 << 20;
/// The table's version-hint file, under its `metadata/` directory.
const VERSION_HINT: &str = "version-hint.text";

/// The payload pointer: what the envelope and the tables do not carry.
#[derive(Debug, Serialize, Deserialize)]
struct IcebergMeta {
    /// The checkpoint LSN this pointer names. The load refuses a pointer
    /// whose LSN disagrees with the envelope's: the two publish separately,
    /// so a disagreement is a torn publication.
    checkpoint_lsn: u64,
    value_encoding: u64,
    next_node_id: i64,
    next_rel_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ontology: Option<String>,
}

pub(crate) fn dump(
    target: &StoreTarget,
    cut: &crate::codec::cut::CheckpointCut<'_>,
) -> Result<crate::version::PublishedMarker> {
    dump_in_chunks(target, cut, ROWS_PER_FILE)
}

/// The checkpoint, with `rows_per_file` rows per Parquet data file. [`dump`]
/// passes the production chunk; the tests pass a small one to exercise tables
/// split across several files.
fn dump_in_chunks(
    target: &StoreTarget,
    cut: &crate::codec::cut::CheckpointCut<'_>,
    rows_per_file: usize,
) -> Result<crate::version::PublishedMarker> {
    if rows_per_file == 0 {
        return Err(Error::storage(
            "an iceberg data file holds at least one row",
        ));
    }
    let ontology = cut.ontology_document();
    let theater = cut.checkpoint_theater_for_write()?;
    let contents = SnapshotContents::from_graph(cut, cut.snapshot_ts())?;
    let wire = catalog::to_json(&contents, &theater);
    let lsn = cut.lsn();
    let timestamp_ms = now_ms()?;

    let node_files = write_data_files(
        target,
        NODES_DIR,
        lsn,
        &contents.nodes,
        rows_per_file,
        parquet_io::write_nodes,
    )?;
    let relationship_files = write_data_files(
        target,
        RELATIONSHIPS_DIR,
        lsn,
        &contents.relationships,
        rows_per_file,
        parquet_io::write_relationships,
    )?;
    commit_table(
        target,
        TableCommit {
            dir: NODES_DIR,
            table: &schema::nodes(),
            lsn,
            timestamp_ms,
            files: node_files,
        },
    )?;
    commit_table(
        target,
        TableCommit {
            dir: RELATIONSHIPS_DIR,
            table: &schema::relationships(),
            lsn,
            timestamp_ms,
            files: relationship_files,
        },
    )?;

    let pointer = IcebergMeta {
        checkpoint_lsn: lsn,
        value_encoding: contents.write_version(ontology.is_some()),
        next_node_id: contents.next_node_id,
        next_rel_id: contents.next_rel_id,
        ontology: ontology.map(str::to_owned),
    };
    let pointer_bytes = serde_json::to_vec(&pointer).map_err(|e| Error::storage(e.to_string()))?;
    drop(contents);
    // The one staged-payload publication: the pointer is the commit's payload,
    // the envelope its commit point. The store-level marker comes from the
    // manifest it stamps, never from the payload's own encoding (ADR-0747).
    let published = publish_staged_payload(
        target,
        &StagedNames {
            what: "iceberg payload pointer",
            live: GRAPH_ICEBERG_META,
            staging: GRAPH_ICEBERG_META_STAGING,
            backup: GRAPH_ICEBERG_META_BACKUP,
        },
        &pointer_bytes,
        cut,
        wire,
    )?;
    crate::schema_files::finish_checkpoint(target, cut, ontology)?;
    Ok(published)
}

/// The current wall-clock time in milliseconds, as the metadata records it.
fn now_ms() -> Result<i64> {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| Error::storage(format!("system clock is before the epoch: {e}")))?;
    i64::try_from(elapsed.as_millis())
        .map_err(|_| Error::storage("system clock exceeds i64 milliseconds"))
}

fn count(value: usize) -> Result<i64> {
    i64::try_from(value).map_err(|_| Error::storage("row count exceeds i64"))
}

/// Write one table's rows as Parquet data files, one per `rows_per_file`
/// chunk, under fresh names: a checkpoint never overwrites a file a live
/// snapshot names. An empty table writes no data file.
fn write_data_files<T>(
    target: &StoreTarget,
    dir: &str,
    lsn: u64,
    rows: &[T],
    rows_per_file: usize,
    write: fn(&[T]) -> Result<Vec<u8>>,
) -> Result<Vec<manifest::DataFile>> {
    let mut files = Vec::new();
    for (index, chunk) in rows.chunks(rows_per_file).enumerate() {
        let bytes = write(chunk)?;
        let path = format!(
            "{dir}/data/{index:05}-{lsn}-{}.parquet",
            crate::vfs::random_hex_16()?
        );
        put_object(target, &path, &bytes)?;
        files.push(manifest::DataFile {
            path,
            record_count: count(chunk.len())?,
            file_size: count(bytes.len())?,
        });
    }
    Ok(files)
}

/// One table's new snapshot: its directory, schema, checkpoint and files.
struct TableCommit<'a> {
    dir: &'a str,
    table: &'a schema::TableSchema,
    lsn: u64,
    timestamp_ms: i64,
    files: Vec<manifest::DataFile>,
}

/// The prior table state resolved once for [`commit_table`]: either the
/// existing document and its next ids, or a freshly created table at version 0.
struct TableState<'a> {
    base: serde_json::Value,
    superseded: Option<metadata::Superseded<'a>>,
    prior_version: u64,
    snapshot_id: i64,
    sequence_number: i64,
}

impl<'a> TableState<'a> {
    fn resolve(
        prior: &'a Option<PriorVersion>,
        dir: &str,
        table: &schema::TableSchema,
        timestamp_ms: i64,
    ) -> Result<Self> {
        match prior {
            Some(prior) => Ok(Self {
                base: prior.doc.clone(),
                superseded: Some(metadata::Superseded {
                    file: &prior.file,
                    timestamp_ms: metadata::last_updated_ms(&prior.doc)?,
                }),
                prior_version: prior.version,
                snapshot_id: metadata::next_snapshot_id(&prior.doc)?,
                sequence_number: metadata::next_sequence_number(&prior.doc)?,
            }),
            None => Ok(Self {
                base: metadata::create(dir, &table_uuid()?, table, timestamp_ms),
                superseded: None,
                prior_version: 0,
                snapshot_id: 1,
                sequence_number: 1,
            }),
        }
    }
}

/// Publish one table's new metadata version and advance its version hint.
/// Used by both [`commit_table`] and [`expire::expire_table`].
pub(super) fn publish_metadata_version(
    target: &StoreTarget,
    dir: &str,
    prior_version: u64,
    document: &serde_json::Value,
) -> Result<u64> {
    let version = prior_version
        .checked_add(1)
        .ok_or_else(|| Error::storage("iceberg metadata versions are exhausted"))?;
    let metadata_bytes = serde_json::to_vec(document).map_err(|e| Error::storage(e.to_string()))?;
    put_object(target, &version_file(dir, version), &metadata_bytes)?;
    put_object(target, &hint_file(dir), version.to_string().as_bytes())?;
    Ok(version)
}

/// Publish one table's new snapshot, in the order the publication protocol
/// requires: manifest, manifest list, metadata version, version hint. Each step
/// writes a fresh name or an unreferenced version, so a crash before the hint
/// leaves the table at its previous version.
fn commit_table(target: &StoreTarget, commit: TableCommit<'_>) -> Result<()> {
    let TableCommit {
        dir,
        table,
        lsn,
        timestamp_ms,
        files,
    } = commit;
    let prior = read_prior(target, dir)?;
    let state = TableState::resolve(&prior, dir, table, timestamp_ms)?;
    let snapshot_id = state.snapshot_id;
    let sequence_number = state.sequence_number;
    let ids = manifest::Commit {
        snapshot_id,
        sequence_number,
    };
    let sync = crate::vfs::random_bytes_16()?;
    let table_schema = table.iceberg.to_string();

    let record_count = files.iter().try_fold(0i64, |sum, file| {
        sum.checked_add(file.record_count)
            .ok_or_else(|| Error::storage("row count exceeds i64"))
    })?;
    let manifest_path = format!("{dir}/metadata/{}-m0.avro", crate::vfs::random_hex_16()?);
    let manifest_bytes = manifest::manifest_bytes(&table_schema, ids, &files, &sync)?;
    put_object(target, &manifest_path, &manifest_bytes)?;
    let manifest_ref = manifest::ManifestRef {
        path: manifest_path,
        length: count(manifest_bytes.len())?,
        snapshot_id,
        sequence_number,
        added_files: i32::try_from(files.len())
            .map_err(|_| Error::storage("data file count exceeds i32"))?,
        added_rows: record_count,
    };

    let list_path = format!(
        "{dir}/metadata/snap-{snapshot_id}-{}.avro",
        crate::vfs::random_hex_16()?
    );
    let list_bytes = manifest::manifest_list_bytes(&[manifest_ref], &sync)?;
    put_object(target, &list_path, &list_bytes)?;

    let document = metadata::append_snapshot(
        state.base,
        state.superseded,
        &metadata::NewSnapshot {
            snapshot_id,
            sequence_number,
            timestamp_ms,
            manifest_list: &list_path,
            checkpoint_lsn: lsn,
            file_count: files.len(),
            record_count,
        },
    )?;
    publish_metadata_version(target, dir, state.prior_version, &document)?;
    Ok(())
}

/// A fresh table UUID: a random 128-bit value in the canonical hyphenated form.
fn table_uuid() -> Result<String> {
    let bits = u128::from_be_bytes(crate::vfs::random_bytes_16()?);
    Ok(relate_core::uuid_hyphenated(bits))
}

fn hint_file(dir: &str) -> String {
    format!("{dir}/metadata/{VERSION_HINT}")
}

fn version_file(dir: &str, version: u64) -> String {
    format!("{dir}/metadata/v{version}.metadata.json")
}

/// A table's current metadata version, as the version hint names it.
pub(super) struct PriorVersion {
    pub(super) version: u64,
    pub(super) file: String,
    pub(super) doc: serde_json::Value,
}

/// The table's current version: `None` on a table never committed. A hint
/// that names a missing or unreadable document is damage, not absence.
pub(super) fn read_prior(target: &StoreTarget, dir: &str) -> Result<Option<PriorVersion>> {
    let Some(hint) = get_object_opt(target, &hint_file(dir))? else {
        return Ok(None);
    };
    let text = std::str::from_utf8(&hint)
        .map_err(|_| Error::storage(format!("{dir} version hint is not text")))?
        .trim();
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::storage(format!(
            "{dir} version hint is not a version number"
        )));
    }
    let version: u64 = text
        .parse()
        .map_err(|_| Error::storage(format!("{dir} version hint is out of range")))?;
    let file = version_file(dir, version);
    let doc = metadata::parse(&get_object(target, &file)?)?;
    Ok(Some(PriorVersion { version, file, doc }))
}

/// The trust boundary for every path a table's metadata names: a path must sit
/// under the table's own directory, with no empty, `.`, `..`, or drive-prefix
/// segment. The metadata arrives from disk, so a name outside the table is a
/// plant, refused before any read.
pub(super) fn check_table_path(path: &str, dir: &str) -> Result<()> {
    let under = path
        .strip_prefix(dir)
        .and_then(|rest| rest.strip_prefix('/'))
        .is_some();
    let clean = path
        .split('/')
        .all(|segment| !segment.is_empty() && segment != "." && segment != "..");
    if under && clean {
        let _ = crate::vfs::root_relative_segments(path)?;
        Ok(())
    } else {
        Err(Error::storage(format!(
            "iceberg metadata names {path}, which is not a file of the {dir} table"
        )))
    }
}

/// Verify that an object's actual count (bytes, files, or rows) matches what
/// its parent metadata recorded.
fn expect_recorded(actual: usize, recorded: i64, detail: std::fmt::Arguments<'_>) -> Result<()> {
    if count(actual)? != recorded {
        return Err(Error::storage(detail.to_string()));
    }
    Ok(())
}

/// The data files one snapshot names, through its manifest list and its
/// manifest, every check applied. Returns the manifest's path and the files.
///
/// This codec writes exactly one manifest per snapshot, so a list naming
/// another count is refused. A truncated manifest or list is caught by the
/// lengths and counts the parents record: the Avro header alone is a valid
/// empty container, so a prefix could otherwise read as an empty table. The
/// expiration helper reads through this same function before it deletes
/// anything, so a damaged snapshot never licenses a delete.
pub(super) fn snapshot_files(
    target: &StoreTarget,
    dir: &str,
    snapshot: &metadata::SnapshotRef,
) -> Result<(String, Vec<manifest::DataFile>)> {
    check_table_path(&snapshot.manifest_list, dir)?;
    let listed = manifest::read_manifest_list(&get_object(target, &snapshot.manifest_list)?)?;
    let [listed] = <[manifest::ManifestRef; 1]>::try_from(listed).map_err(|listed| {
        Error::storage(format!(
            "{} lists {} manifests; this codec writes exactly one",
            snapshot.manifest_list,
            listed.len()
        ))
    })?;
    check_table_path(&listed.path, dir)?;
    let bytes = get_object(target, &listed.path)?;
    expect_recorded(
        bytes.len(),
        listed.length,
        format_args!(
            "{} is {} bytes; its manifest list records {}",
            listed.path,
            bytes.len(),
            listed.length
        ),
    )?;
    let files = manifest::read_manifest(&bytes)?;
    expect_recorded(
        files.len(),
        i64::from(listed.added_files),
        format_args!(
            "{} lists {} files; its manifest list records {}",
            listed.path,
            files.len(),
            listed.added_files
        ),
    )?;
    for file in &files {
        check_table_path(&file.path, dir)?;
    }
    Ok((listed.path, files))
}

/// The table's live data files at `lsn`: the snapshot whose summary records
/// that LSN, read through [`snapshot_files`].
fn data_files_at(target: &StoreTarget, dir: &str, lsn: u64) -> Result<Vec<manifest::DataFile>> {
    let prior = read_prior(target, dir)?
        .ok_or_else(|| Error::storage(format!("{dir} has no version hint")))?;
    let snapshot = metadata::snapshot_for_lsn(&prior.doc, lsn)?.ok_or_else(|| {
        Error::storage(format!(
            "{dir} holds no snapshot at checkpoint LSN {lsn}: the table is damaged"
        ))
    })?;
    Ok(snapshot_files(target, dir, &snapshot)?.1)
}

/// Read one table's rows from its data files, checking each file against its
/// manifest's record count.
fn read_table<T>(
    target: &StoreTarget,
    dir: &str,
    lsn: u64,
    read: impl Fn(Vec<u8>) -> Result<Vec<T>>,
) -> Result<Vec<T>> {
    let mut rows = Vec::new();
    for file in data_files_at(target, dir, lsn)? {
        let bytes = get_object(target, &file.path)?;
        expect_recorded(
            bytes.len(),
            file.file_size,
            format_args!(
                "{} is {} bytes; its manifest records {}",
                file.path,
                bytes.len(),
                file.file_size
            ),
        )?;
        let decoded = read(bytes)?;
        expect_recorded(
            decoded.len(),
            file.record_count,
            format_args!(
                "{} holds {} rows; its manifest records {}",
                file.path,
                decoded.len(),
                file.record_count
            ),
        )?;
        rows.extend(decoded);
    }
    Ok(rows)
}

fn read_pointer(target: &StoreTarget) -> Result<Option<IcebergMeta>> {
    let Some(bytes) = get_object_opt(target, GRAPH_ICEBERG_META)? else {
        return Ok(None);
    };
    let pointer = serde_json::from_slice(&bytes)
        .map_err(|e| Error::storage(format!("{GRAPH_ICEBERG_META}: {e}")))?;
    Ok(Some(pointer))
}

/// Load the snapshot at the envelope's checkpoint LSN. The envelope gives the
/// catalog and the marker; the pointer gives the LSN check, the value encoding,
/// the next ids and the ontology; each table gives its rows at that LSN.
pub(crate) fn load_with_checkpoint_lsn<G: relate_engine_api::SnapshotGraph>(
    target: &StoreTarget,
) -> Result<LoadedSnapshot<G>> {
    let Some((manifest, marker)) = read_codec_manifest(target)? else {
        return Ok(LoadedSnapshot::empty(0));
    };
    let Some(pointer) = read_pointer(target)? else {
        return Err(missing_payload(&manifest, GRAPH_ICEBERG_META));
    };
    if pointer.checkpoint_lsn != manifest.envelope.checkpoint_lsn {
        return Err(checkpoint_identity_mismatch(
            &manifest,
            "payload pointer",
            pointer.checkpoint_lsn,
        ));
    }
    let encoding = pointer.value_encoding;
    check_payload_encoding(encoding, pointer.ontology.is_some())?;
    let lsn = pointer.checkpoint_lsn;
    let nodes: Vec<Node> = read_table(target, NODES_DIR, lsn, |bytes| {
        parquet_io::read_nodes(bytes, encoding)
    })?;
    let relationships: Vec<Relationship> = read_table(target, RELATIONSHIPS_DIR, lsn, |bytes| {
        parquet_io::read_relationships(bytes, encoding)
    })?;
    let rows = SnapshotRows {
        nodes,
        relationships,
        next_node_id: pointer.next_node_id,
        next_rel_id: pointer.next_rel_id,
    };
    assemble_loaded(rows, &manifest, pointer.ontology, marker)
}

/// The snapshot's accounted bytes: the envelope, the pointer, and every file
/// the two tables hold (data, manifests, manifest lists and metadata
/// versions), through the one size-accounting policy.
pub(crate) fn snapshot_data_bytes(target: &StoreTarget) -> Result<u64> {
    let mut names: Vec<String> = SnapshotCodecKind::Iceberg
        .checkpoint_objects()
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    for dir in TABLE_DIRS {
        for sub in TABLE_OBJECT_DIRS {
            for entry in target.vfs.list_dir(&format!("{dir}/{sub}"))? {
                names.push(format!("{dir}/{sub}/{entry}"));
            }
        }
    }
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    crate::snapshot::sum_object_bytes(target, &refs)
}

/// The store's evidence: its payload pointer, beside the shared envelope.
pub(crate) fn has_store_files(target: &StoreTarget) -> Result<bool> {
    object_exists(target, GRAPH_ICEBERG_META)
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    #[test]
    fn the_tables_live_under_the_codec_directory() {
        for dir in TABLE_DIRS {
            assert!(dir.starts_with(super::super::ICEBERG_DIR));
            assert!(dir[super::super::ICEBERG_DIR.len()..].starts_with('/'));
        }
    }

    #[test]
    fn a_path_outside_the_table_is_refused() {
        assert!(check_table_path("iceberg/nodes/data/a.parquet", NODES_DIR).is_ok());
        for bad in [
            "manifest.json",
            "iceberg/relationships/data/a.parquet",
            "iceberg/nodes/../relationships/a.parquet",
            "iceberg/nodes//a.parquet",
            "/iceberg/nodes/a.parquet",
            "iceberg/nodes/./a.parquet",
            "iceberg/nodes/data/C:/x",
        ] {
            assert!(
                check_table_path(bad, NODES_DIR).is_err(),
                "{bad} must be refused"
            );
        }
    }
}
