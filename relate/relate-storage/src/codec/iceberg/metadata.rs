//! The Apache Iceberg v2 table metadata document, `vN.metadata.json`
//! (ADR-0829): the snapshot list, the snapshot and metadata logs and the
//! `main` branch. A checkpoint appends one snapshot to the document it read.
//!
//! The document is edited as JSON, not deserialized into a struct, so any
//! field this codec does not model is carried forward untouched. The reads
//! check exactly the fields the codec depends on and refuse a document that
//! lacks them.

use relate_core::{Error, Result};
use serde_json::{json, Map, Value};

use super::schema::TableSchema;

/// The snapshot summary key that records the checkpoint LSN a snapshot holds.
pub(crate) const LSN_SUMMARY_KEY: &str = "relate.checkpoint-lsn";
/// The branch every checkpoint advances.
const MAIN_BRANCH: &str = "main";
/// The partition-id watermark an unpartitioned table starts from.
const LAST_PARTITION_ID: i64 = 999;

fn malformed(detail: impl std::fmt::Display) -> Error {
    Error::storage(format!("iceberg table metadata: {detail}"))
}

/// A new snapshot a checkpoint appends to a table.
pub(crate) struct NewSnapshot<'a> {
    pub(crate) snapshot_id: i64,
    pub(crate) sequence_number: i64,
    pub(crate) timestamp_ms: i64,
    /// The store-relative path of the snapshot's manifest list.
    pub(crate) manifest_list: &'a str,
    pub(crate) checkpoint_lsn: u64,
    pub(crate) file_count: usize,
    pub(crate) record_count: i64,
}

/// The metadata file a new version supersedes, for the metadata log.
pub(crate) struct Superseded<'a> {
    pub(crate) file: &'a str,
    pub(crate) timestamp_ms: i64,
}

/// A snapshot the metadata names: its id and its manifest-list path.
pub(crate) struct SnapshotRef {
    pub(crate) snapshot_id: i64,
    pub(crate) manifest_list: String,
}

/// The metadata document of a table with no snapshots yet.
pub(crate) fn create(location: &str, table_uuid: &str, table: &TableSchema, now_ms: i64) -> Value {
    json!({
        "format-version": 2,
        "table-uuid": table_uuid,
        "location": location,
        "last-sequence-number": 0,
        "last-updated-ms": now_ms,
        "last-column-id": table.last_column_id,
        "schemas": [table.iceberg.clone()],
        "current-schema-id": 0,
        "partition-specs": [{ "spec-id": 0, "fields": [] }],
        "default-spec-id": 0,
        "last-partition-id": LAST_PARTITION_ID,
        "properties": {},
        "snapshots": [],
        "snapshot-log": [],
        "metadata-log": [],
        "sort-orders": [{ "order-id": 0, "fields": [] }],
        "default-sort-order-id": 0,
    })
}

/// Parse a metadata document read from the store, refusing a version this
/// codec does not write.
pub(crate) fn parse(bytes: &[u8]) -> Result<Value> {
    let value: Value =
        serde_json::from_slice(bytes).map_err(|e| malformed(format_args!("not JSON: {e}")))?;
    if value.get("format-version").and_then(Value::as_i64) != Some(2) {
        return Err(malformed("format-version is not 2"));
    }
    if value.get("snapshots").and_then(Value::as_array).is_none() {
        return Err(malformed("no snapshots array"));
    }
    Ok(value)
}

fn object_mut(metadata: &mut Value) -> Result<&mut Map<String, Value>> {
    metadata
        .as_object_mut()
        .ok_or_else(|| malformed("the document is not an object"))
}

fn array_mut<'a>(object: &'a mut Map<String, Value>, key: &str) -> Result<&'a mut Vec<Value>> {
    object
        .get_mut(key)
        .and_then(Value::as_array_mut)
        .ok_or_else(|| malformed(format_args!("no {key} array")))
}

fn i64_field(value: &Value, key: &str) -> Result<i64> {
    value
        .get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| malformed(format_args!("no integer {key}")))
}

/// The document's snapshots, in the order the document lists them.
pub(crate) fn snapshots(metadata: &Value) -> Result<&[Value]> {
    metadata
        .get("snapshots")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| malformed("no snapshots array"))
}

/// The next snapshot id: one past the largest the document names.
pub(crate) fn next_snapshot_id(metadata: &Value) -> Result<i64> {
    let largest = snapshots(metadata)?
        .iter()
        .map(|snapshot| i64_field(snapshot, "snapshot-id"))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .max()
        .unwrap_or(0);
    largest
        .checked_add(1)
        .ok_or_else(|| malformed("snapshot ids are exhausted"))
}

/// The next sequence number: one past the document's last.
pub(crate) fn next_sequence_number(metadata: &Value) -> Result<i64> {
    i64_field(metadata, "last-sequence-number")?
        .checked_add(1)
        .ok_or_else(|| malformed("sequence numbers are exhausted"))
}

/// The document's last-update time: the time its version was written, which
/// the metadata log records when a later version supersedes it.
pub(crate) fn last_updated_ms(metadata: &Value) -> Result<i64> {
    i64_field(metadata, "last-updated-ms")
}

/// The checkpoint LSN a snapshot's summary records, when it records one.
fn summary_lsn(snapshot: &Value) -> Option<u64> {
    snapshot
        .get("summary")
        .and_then(|summary| summary.get(LSN_SUMMARY_KEY))
        .and_then(Value::as_str)
        .and_then(|text| text.parse().ok())
}

/// The snapshot whose summary records `lsn`. When a same-LSN retry left more
/// than one, the newest (highest sequence number) wins. `None` when no
/// snapshot holds that LSN.
pub(crate) fn snapshot_for_lsn(metadata: &Value, lsn: u64) -> Result<Option<SnapshotRef>> {
    let mut best: Option<&Value> = None;
    for snapshot in snapshots(metadata)? {
        if summary_lsn(snapshot) != Some(lsn) {
            continue;
        }
        let newer = match best {
            None => true,
            Some(current) => {
                i64_field(snapshot, "sequence-number")? > i64_field(current, "sequence-number")?
            }
        };
        if newer {
            best = Some(snapshot);
        }
    }
    best.map(snapshot_ref).transpose()
}

/// Read a snapshot's identity and manifest-list path.
pub(crate) fn snapshot_ref(snapshot: &Value) -> Result<SnapshotRef> {
    let manifest_list = snapshot
        .get("manifest-list")
        .and_then(Value::as_str)
        .ok_or_else(|| malformed("a snapshot names no manifest list"))?;
    Ok(SnapshotRef {
        snapshot_id: i64_field(snapshot, "snapshot-id")?,
        manifest_list: manifest_list.to_owned(),
    })
}

/// Append `snapshot` to the document: the snapshot list, the snapshot log, the
/// metadata log (when a superseded version exists) and the `main` branch.
pub(crate) fn append_snapshot(
    mut metadata: Value,
    superseded: Option<Superseded<'_>>,
    snapshot: &NewSnapshot<'_>,
) -> Result<Value> {
    let object = object_mut(&mut metadata)?;
    let parent = object.get("current-snapshot-id").cloned();
    let mut entry = json!({
        "snapshot-id": snapshot.snapshot_id,
        "sequence-number": snapshot.sequence_number,
        "timestamp-ms": snapshot.timestamp_ms,
        "manifest-list": snapshot.manifest_list,
        "summary": {
            "operation": "overwrite",
            LSN_SUMMARY_KEY: snapshot.checkpoint_lsn.to_string(),
            "added-data-files": snapshot.file_count.to_string(),
            "added-records": snapshot.record_count.to_string(),
            "total-records": snapshot.record_count.to_string(),
        },
        "schema-id": 0,
    });
    if let Some(parent) = parent {
        entry["parent-snapshot-id"] = parent;
    }
    array_mut(object, "snapshots")?.push(entry);
    array_mut(object, "snapshot-log")?.push(json!({
        "snapshot-id": snapshot.snapshot_id,
        "timestamp-ms": snapshot.timestamp_ms,
    }));
    if let Some(superseded) = superseded {
        array_mut(object, "metadata-log")?.push(json!({
            "metadata-file": superseded.file,
            "timestamp-ms": superseded.timestamp_ms,
        }));
    }
    object.insert("current-snapshot-id".into(), json!(snapshot.snapshot_id));
    object.insert(
        "last-sequence-number".into(),
        json!(snapshot.sequence_number),
    );
    object.insert("last-updated-ms".into(), json!(snapshot.timestamp_ms));
    object.insert(
        "refs".into(),
        json!({ MAIN_BRANCH: { "snapshot-id": snapshot.snapshot_id, "type": "branch" } }),
    );
    Ok(metadata)
}

/// The document with every snapshot but the newest `keep_last` and the one
/// `pinned` LSN names removed, along with the snapshot and metadata logs that
/// point at them. The metadata log is cleared: the superseded versions it
/// named are retired with the snapshots they carry. Returns the new document
/// and the number of snapshots it dropped.
pub(crate) fn retain_last(
    metadata: &Value,
    keep_last: usize,
    pinned: Option<u64>,
) -> Result<(Value, usize)> {
    let mut ordered: Vec<(i64, i64, Option<u64>)> = Vec::new();
    for snapshot in snapshots(metadata)? {
        ordered.push((
            i64_field(snapshot, "sequence-number")?,
            i64_field(snapshot, "snapshot-id")?,
            summary_lsn(snapshot),
        ));
    }
    ordered.sort_unstable_by_key(|(sequence, _, _)| *sequence);
    let split = ordered.len().saturating_sub(keep_last);
    let pinned_id = match pinned {
        Some(lsn) => snapshot_for_lsn(metadata, lsn)?.map(|snapshot| snapshot.snapshot_id),
        None => None,
    };

    let mut retained_ids = Vec::new();
    let mut dropped = 0usize;
    for (index, (_, id, _)) in ordered.iter().enumerate() {
        if index >= split || Some(*id) == pinned_id {
            retained_ids.push(*id);
        } else {
            dropped += 1;
        }
    }

    let mut next = metadata.clone();
    let object = object_mut(&mut next)?;
    let kept: Vec<Value> = snapshots(metadata)?
        .iter()
        .filter_map(|snapshot| {
            let id = snapshot.get("snapshot-id").and_then(Value::as_i64)?;
            retained_ids.contains(&id).then(|| snapshot.clone())
        })
        .collect();
    object.insert("snapshots".into(), Value::Array(kept));
    let log = array_mut(object, "snapshot-log")?;
    log.retain(|entry| {
        entry
            .get("snapshot-id")
            .and_then(Value::as_i64)
            .is_some_and(|id| retained_ids.contains(&id))
    });
    object.insert("metadata-log".into(), Value::Array(Vec::new()));
    Ok((next, dropped))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> TableSchema {
        super::super::schema::nodes()
    }

    fn snapshot(lsn: u64) -> NewSnapshot<'static> {
        NewSnapshot {
            snapshot_id: 0,
            sequence_number: 0,
            timestamp_ms: 1_000,
            manifest_list: "list.avro",
            checkpoint_lsn: lsn,
            file_count: 1,
            record_count: 2,
        }
    }

    fn appended(metadata: Value, lsn: u64, id: i64, seq: i64) -> Value {
        let mut snap = snapshot(lsn);
        snap.snapshot_id = id;
        snap.sequence_number = seq;
        snap.timestamp_ms = 1_000 + seq;
        let superseded = (seq > 1).then_some(Superseded {
            file: "v.metadata.json",
            timestamp_ms: 999,
        });
        append_snapshot(metadata, superseded, &snap).unwrap()
    }

    #[test]
    fn a_snapshot_is_found_by_the_lsn_it_records() {
        let mut metadata = create("iceberg/nodes", "uuid", &table(), 1);
        metadata = appended(metadata, 10, 1, 1);
        metadata = appended(metadata, 20, 2, 2);
        assert_eq!(
            snapshot_for_lsn(&metadata, 10)
                .unwrap()
                .unwrap()
                .snapshot_id,
            1
        );
        assert_eq!(
            snapshot_for_lsn(&metadata, 20)
                .unwrap()
                .unwrap()
                .snapshot_id,
            2
        );
        assert!(snapshot_for_lsn(&metadata, 15).unwrap().is_none());
    }

    #[test]
    fn a_same_lsn_retry_resolves_to_the_newest_snapshot() {
        let mut metadata = create("iceberg/nodes", "uuid", &table(), 1);
        metadata = appended(metadata, 10, 1, 1);
        metadata = appended(metadata, 10, 2, 2);
        let found = snapshot_for_lsn(&metadata, 10).unwrap().unwrap();
        assert_eq!(found.snapshot_id, 2);
    }

    #[test]
    fn the_next_ids_follow_the_largest_named() {
        let mut metadata = create("iceberg/nodes", "uuid", &table(), 1);
        assert_eq!(next_snapshot_id(&metadata).unwrap(), 1);
        assert_eq!(next_sequence_number(&metadata).unwrap(), 1);
        metadata = appended(metadata, 10, 7, 1);
        assert_eq!(next_snapshot_id(&metadata).unwrap(), 8);
        assert_eq!(next_sequence_number(&metadata).unwrap(), 2);
    }

    #[test]
    fn retention_keeps_the_newest_and_the_pinned_lsn() {
        let mut metadata = create("iceberg/nodes", "uuid", &table(), 1);
        for (lsn, id) in [(10u64, 1i64), (20, 2), (30, 3), (40, 4)] {
            metadata = appended(metadata, lsn, id, id);
        }
        let (kept, dropped) = retain_last(&metadata, 2, Some(10)).unwrap();
        assert_eq!(dropped, 1);
        let ids: Vec<i64> = snapshots(&kept)
            .unwrap()
            .iter()
            .map(|s| s["snapshot-id"].as_i64().unwrap())
            .collect();
        assert_eq!(ids, vec![1, 3, 4]);
        assert_eq!(kept["metadata-log"], json!([]));
    }

    #[test]
    fn a_document_that_is_not_version_two_is_refused() {
        let text = br#"{"format-version":1,"snapshots":[]}"#;
        assert!(parse(text).is_err());
    }
}
