//! The Apache Iceberg v2 manifest and manifest-list records (ADR-0829), as
//! the Avro schemas the [`avro`] container carries. A manifest lists data
//! files; a manifest list points at manifests. Each checkpoint writes one
//! manifest per table and one manifest list naming it, so a snapshot's live
//! files are exactly the data files its own manifest adds.
//!
//! Only the fields a reader needs to find and validate the data files are
//! written. The optional statistics and partition fields are omitted, which
//! the Iceberg v2 specification allows for an unpartitioned table.

use relate_core::{Error, Result};

use super::avro::{self, optional, Field, Record, Schema, Value, SYNC_LEN};

/// The manifest entry status of a file the snapshot adds.
pub(crate) const STATUS_ADDED: i32 = 1;
/// The manifest entry status of a file a snapshot carries from its parent.
const STATUS_EXISTING: i32 = 0;
/// The manifest entry status of a file a snapshot removes. Not written here.
const STATUS_DELETED: i32 = 2;
/// The content kind of a data file and of a manifest of data files.
const CONTENT_DATA: i32 = 0;
const FORMAT_PARQUET: &str = "PARQUET";

fn field(name: &'static str, field_id: i32, schema: Schema) -> Field {
    Field {
        name,
        field_id,
        schema,
    }
}

fn record(name: &'static str, fields: Vec<Field>) -> Record {
    Record { name, fields }
}

/// The `data_file` struct of a manifest entry.
fn data_file_record() -> Record {
    record(
        "data_file",
        vec![
            field("content", 134, Schema::Int),
            field("file_path", 100, Schema::String),
            field("file_format", 101, Schema::String),
            field("partition", 102, Schema::Record(record("r102", Vec::new()))),
            field("record_count", 103, Schema::Long),
            field("file_size_in_bytes", 104, Schema::Long),
        ],
    )
}

/// The `manifest_entry` record a manifest holds.
fn manifest_entry_record() -> Record {
    record(
        "manifest_entry",
        vec![
            field("status", 0, Schema::Int),
            field("snapshot_id", 1, optional(Schema::Long)),
            field("sequence_number", 3, optional(Schema::Long)),
            field("file_sequence_number", 4, optional(Schema::Long)),
            field("data_file", 2, Schema::Record(data_file_record())),
        ],
    )
}

/// The `manifest_file` record a manifest list holds.
fn manifest_file_record() -> Record {
    record(
        "manifest_file",
        vec![
            field("manifest_path", 500, Schema::String),
            field("manifest_length", 501, Schema::Long),
            field("partition_spec_id", 502, Schema::Int),
            field("content", 517, Schema::Int),
            field("sequence_number", 515, Schema::Long),
            field("min_sequence_number", 516, Schema::Long),
            field("added_snapshot_id", 503, Schema::Long),
            field("added_files_count", 504, Schema::Int),
            field("existing_files_count", 505, Schema::Int),
            field("deleted_files_count", 506, Schema::Int),
            field("added_rows_count", 512, Schema::Long),
            field("existing_rows_count", 513, Schema::Long),
            field("deleted_rows_count", 514, Schema::Long),
        ],
    )
}

/// One data file a manifest lists: the store-relative path, the rows it
/// holds and its byte size.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DataFile {
    pub(crate) path: String,
    pub(crate) record_count: i64,
    pub(crate) file_size: i64,
}

/// One manifest a manifest list points at.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ManifestRef {
    pub(crate) path: String,
    pub(crate) length: i64,
    pub(crate) snapshot_id: i64,
    pub(crate) sequence_number: i64,
    pub(crate) added_files: i32,
    pub(crate) added_rows: i64,
}

/// The snapshot a manifest or manifest list belongs to.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Commit {
    pub(crate) snapshot_id: i64,
    pub(crate) sequence_number: i64,
}

/// Encode one table manifest listing `files` as added by `commit`.
/// `table_schema` is the Iceberg schema JSON the manifest header carries.
pub(crate) fn manifest_bytes(
    table_schema: &str,
    commit: Commit,
    files: &[DataFile],
    sync: &[u8; SYNC_LEN],
) -> Result<Vec<u8>> {
    let entry_schema = manifest_entry_record();
    let data_schema = data_file_record();
    let entries: Vec<Value> = files
        .iter()
        .map(|file| {
            let data_file = data_schema.row(vec![
                ("content", Value::Int(CONTENT_DATA)),
                ("file_path", Value::String(file.path.clone())),
                ("file_format", Value::String(FORMAT_PARQUET.to_owned())),
                ("partition", Value::Record(Vec::new())),
                ("record_count", Value::Long(file.record_count)),
                ("file_size_in_bytes", Value::Long(file.file_size)),
            ])?;
            entry_schema.row(vec![
                ("status", Value::Int(STATUS_ADDED)),
                ("snapshot_id", Value::some(Value::Long(commit.snapshot_id))),
                (
                    "sequence_number",
                    Value::some(Value::Long(commit.sequence_number)),
                ),
                (
                    "file_sequence_number",
                    Value::some(Value::Long(commit.sequence_number)),
                ),
                ("data_file", data_file),
            ])
        })
        .collect::<Result<Vec<_>>>()?;
    avro::write_container(
        &Schema::Record(entry_schema),
        &[
            ("schema", table_schema.as_bytes()),
            ("schema-id", b"0"),
            ("partition-spec", b"[]"),
            ("partition-spec-id", b"0"),
            ("format-version", b"2"),
            ("content", b"data"),
        ],
        &entries,
        sync,
    )
}

/// Encode one manifest list naming `manifests`, all added by `commit`.
pub(crate) fn manifest_list_bytes(
    manifests: &[ManifestRef],
    sync: &[u8; SYNC_LEN],
) -> Result<Vec<u8>> {
    let list_schema = manifest_file_record();
    let entries: Vec<Value> = manifests
        .iter()
        .map(|manifest| {
            list_schema.row(vec![
                ("manifest_path", Value::String(manifest.path.clone())),
                ("manifest_length", Value::Long(manifest.length)),
                ("partition_spec_id", Value::Int(0)),
                ("content", Value::Int(CONTENT_DATA)),
                ("sequence_number", Value::Long(manifest.sequence_number)),
                ("min_sequence_number", Value::Long(manifest.sequence_number)),
                ("added_snapshot_id", Value::Long(manifest.snapshot_id)),
                ("added_files_count", Value::Int(manifest.added_files)),
                ("existing_files_count", Value::Int(0)),
                ("deleted_files_count", Value::Int(0)),
                ("added_rows_count", Value::Long(manifest.added_rows)),
                ("existing_rows_count", Value::Long(0)),
                ("deleted_rows_count", Value::Long(0)),
            ])
        })
        .collect::<Result<Vec<_>>>()?;
    avro::write_container(
        &Schema::Record(list_schema),
        &[("format-version", b"2")],
        &entries,
        sync,
    )
}

/// A record's named fields, read back from one decoded row.
struct Row<'a> {
    record: &'a Record,
    values: Vec<Value>,
}

impl<'a> Row<'a> {
    fn new(record: &'a Record, value: Value) -> Result<Self> {
        match value {
            Value::Record(values) if values.len() == record.fields.len() => {
                Ok(Self { record, values })
            }
            _ => Err(avro::malformed("a row does not match its record schema")),
        }
    }

    fn get(&self, name: &str) -> Result<&Value> {
        let index = self
            .record
            .fields
            .iter()
            .position(|field| field.name == name)
            .ok_or_else(|| avro::malformed(format_args!("no field named {name}")))?;
        Ok(&self.values[index])
    }

    fn long(&self, name: &str) -> Result<i64> {
        match self.get(name)? {
            Value::Long(value) => Ok(*value),
            _ => Err(avro::malformed(format_args!("field {name} is not a long"))),
        }
    }

    fn int(&self, name: &str) -> Result<i32> {
        match self.get(name)? {
            Value::Int(value) => Ok(*value),
            _ => Err(avro::malformed(format_args!("field {name} is not an int"))),
        }
    }

    fn string(&self, name: &str) -> Result<String> {
        match self.get(name)? {
            Value::String(value) => Ok(value.clone()),
            _ => Err(avro::malformed(format_args!(
                "field {name} is not a string"
            ))),
        }
    }
}

/// Decode a manifest list into the manifests it names.
pub(crate) fn read_manifest_list(bytes: &[u8]) -> Result<Vec<ManifestRef>> {
    let record = manifest_file_record();
    avro::read_container(bytes, &Schema::Record(record.clone()))?
        .into_iter()
        .map(|value| {
            let row = Row::new(&record, value)?;
            Ok(ManifestRef {
                path: row.string("manifest_path")?,
                length: row.long("manifest_length")?,
                snapshot_id: row.long("added_snapshot_id")?,
                sequence_number: row.long("sequence_number")?,
                added_files: row.int("added_files_count")?,
                added_rows: row.long("added_rows_count")?,
            })
        })
        .collect()
}

/// Decode a manifest into the live data files it lists. Deleted entries are
/// skipped; any file that is not a Parquet data file is refused.
pub(crate) fn read_manifest(bytes: &[u8]) -> Result<Vec<DataFile>> {
    let entry_record = manifest_entry_record();
    let data_record = data_file_record();
    let mut files = Vec::new();
    for value in avro::read_container(bytes, &Schema::Record(entry_record.clone()))? {
        let entry = Row::new(&entry_record, value)?;
        let status = entry.int("status")?;
        if status == STATUS_DELETED {
            continue;
        }
        if status != STATUS_ADDED && status != STATUS_EXISTING {
            return Err(Error::storage(format!(
                "iceberg manifest entry has unknown status {status}"
            )));
        }
        let data = Row::new(&data_record, entry.get("data_file")?.clone())?;
        if data.int("content")? != CONTENT_DATA {
            return Err(Error::storage(
                "iceberg manifest lists a file that is not a data file",
            ));
        }
        if data.string("file_format")? != FORMAT_PARQUET {
            return Err(Error::storage(
                "iceberg manifest lists a file that is not a Parquet file",
            ));
        }
        files.push(DataFile {
            path: data.string("file_path")?,
            record_count: data.long("record_count")?,
            file_size: data.long("file_size_in_bytes")?,
        });
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SYNC: [u8; SYNC_LEN] = *b"fedcba9876543210";

    #[test]
    fn a_manifest_round_trips_its_data_files() {
        let files = vec![
            DataFile {
                path: "iceberg/nodes/data/00000-7-aa.parquet".into(),
                record_count: 3,
                file_size: 512,
            },
            DataFile {
                path: "iceberg/nodes/data/00001-7-bb.parquet".into(),
                record_count: 0,
                file_size: 96,
            },
        ];
        let commit = Commit {
            snapshot_id: 4,
            sequence_number: 2,
        };
        let bytes = manifest_bytes("{}", commit, &files, &SYNC).unwrap();
        assert_eq!(read_manifest(&bytes).unwrap(), files);
    }

    #[test]
    fn a_manifest_list_round_trips_its_manifests() {
        let manifests = vec![ManifestRef {
            path: "iceberg/nodes/metadata/m0.avro".into(),
            length: 321,
            snapshot_id: 4,
            sequence_number: 2,
            added_files: 2,
            added_rows: 3,
        }];
        let bytes = manifest_list_bytes(&manifests, &SYNC).unwrap();
        assert_eq!(read_manifest_list(&bytes).unwrap(), manifests);
    }

    #[test]
    fn a_manifest_list_is_not_read_as_a_manifest() {
        let manifests = vec![ManifestRef {
            path: "m".into(),
            length: 1,
            snapshot_id: 1,
            sequence_number: 1,
            added_files: 0,
            added_rows: 0,
        }];
        let bytes = manifest_list_bytes(&manifests, &SYNC).unwrap();
        assert!(read_manifest(&bytes).is_err());
    }
}
