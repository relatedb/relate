//! A minimal Avro Object Container File (OCF) writer and reader for the two
//! Apache Iceberg v2 manifest schemas this codec writes (ADR-0829): the
//! manifest list (`manifest_file`) and the manifest (`manifest_entry`).
//!
//! The encoder covers exactly the Avro types those schemas use: `null`,
//! `int`, `long`, `string`, unions and records. It has no compression, no
//! logical types and no maps or arrays (the manifests omit the optional
//! collection fields). It adds no crate dependency.
//!
//! Schemas are values in code, not parsed from JSON. The writer emits the
//! schema's JSON into the file header, and the reader refuses any file whose
//! header schema is not byte-identical to the one the caller expects, so a
//! foreign or drifted file is a typed error and never misread.

use relate_core::{Error, Result};

const MAGIC: [u8; 4] = *b"Obj\x01";
/// The length of an OCF block's sync marker.
pub(crate) const SYNC_LEN: usize = 16;
/// Records per block: bounds the size of one block buffer.
const RECORDS_PER_BLOCK: usize = 4096;

/// An Avro schema, restricted to the types the Iceberg manifests use.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Schema {
    Null,
    Int,
    Long,
    String,
    /// A union: the value is encoded as its branch index, then the branch.
    Union(Vec<Schema>),
    Record(Record),
}

/// A named record: the top-level schema of an OCF file, or a nested struct.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Record {
    pub(crate) name: &'static str,
    pub(crate) fields: Vec<Field>,
}

/// One record field. `field_id` is the Iceberg `field-id` attribute.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Field {
    pub(crate) name: &'static str,
    pub(crate) field_id: i32,
    pub(crate) schema: Schema,
}

/// A value of one of the [`Schema`] types.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Value {
    Null,
    Int(i32),
    Long(i64),
    String(String),
    /// A union value: the branch index and the value under that branch.
    Union(usize, Box<Value>),
    /// A record's field values, in schema order.
    Record(Vec<Value>),
}

impl Schema {
    /// The Avro JSON form, as written into the OCF header. Iceberg's
    /// `field-id` attribute is carried on each record field.
    pub(crate) fn to_json(&self) -> serde_json::Value {
        use serde_json::{json, Value as Json};
        match self {
            Schema::Null => json!("null"),
            Schema::Int => json!("int"),
            Schema::Long => json!("long"),
            Schema::String => json!("string"),
            Schema::Union(branches) => Json::Array(branches.iter().map(Schema::to_json).collect()),
            Schema::Record(record) => json!({
                "type": "record",
                "name": record.name,
                "fields": record
                    .fields
                    .iter()
                    .map(|field| json!({
                        "name": field.name,
                        "type": field.schema.to_json(),
                        "field-id": field.field_id,
                    }))
                    .collect::<Vec<_>>(),
            }),
        }
    }

    /// The header text: the JSON form's compact serialization, the bytes the
    /// reader compares against.
    pub(crate) fn header_text(&self) -> String {
        self.to_json().to_string()
    }
}

/// An optional schema: `["null", schema]`, the Iceberg optional-field form.
pub(crate) fn optional(schema: Schema) -> Schema {
    Schema::Union(vec![Schema::Null, schema])
}

impl Value {
    /// The present branch of an optional field.
    pub(crate) fn some(value: Value) -> Value {
        Value::Union(1, Box::new(value))
    }
}

impl Record {
    /// Build one `Value::Record` from name-addressed field values, ordered and
    /// arity-checked against `self.fields`. The schema is the single source of
    /// field order for both writers and readers.
    pub(crate) fn row(&self, entries: Vec<(&str, Value)>) -> Result<Value> {
        if entries.len() != self.fields.len() {
            return Err(malformed(format_args!(
                "record {} expects {} fields, got {}",
                self.name,
                self.fields.len(),
                entries.len()
            )));
        }
        let mut by_name: std::collections::HashMap<&str, Value> = entries.into_iter().collect();
        let mut ordered = Vec::with_capacity(self.fields.len());
        for field in &self.fields {
            let value = by_name.remove(field.name).ok_or_else(|| {
                malformed(format_args!(
                    "record {} is missing field {}",
                    self.name, field.name
                ))
            })?;
            ordered.push(value);
        }
        Ok(Value::Record(ordered))
    }
}

pub(crate) fn malformed(detail: impl std::fmt::Display) -> Error {
    Error::storage(format!("avro: {detail}"))
}

fn length(len: usize) -> Result<i64> {
    i64::try_from(len).map_err(|_| malformed("length exceeds i64"))
}

/// Append a zigzag varint, the Avro `int` and `long` wire form.
fn write_long(out: &mut Vec<u8>, n: i64) {
    let mut z = ((n << 1) ^ (n >> 63)) as u64;
    loop {
        if z & !0x7f == 0 {
            out.push(z as u8);
            return;
        }
        out.push((z & 0x7f) as u8 | 0x80);
        z >>= 7;
    }
}

fn write_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> Result<()> {
    write_long(out, length(bytes.len())?);
    out.extend_from_slice(bytes);
    Ok(())
}

/// Encode one value under its schema. A value that does not match its
/// schema is a typed error: the writer never coerces.
fn encode(schema: &Schema, value: &Value, out: &mut Vec<u8>) -> Result<()> {
    match (schema, value) {
        (Schema::Null, Value::Null) => {}
        (Schema::Int, Value::Int(v)) => write_long(out, i64::from(*v)),
        (Schema::Long, Value::Long(v)) => write_long(out, *v),
        (Schema::String, Value::String(text)) => write_bytes(out, text.as_bytes())?,
        (Schema::Union(branches), Value::Union(index, inner)) => {
            let branch = branches
                .get(*index)
                .ok_or_else(|| malformed(format_args!("union branch {index} out of range")))?;
            write_long(out, length(*index)?);
            encode(branch, inner, out)?;
        }
        (Schema::Record(record), Value::Record(values)) if values.len() == record.fields.len() => {
            for (field, value) in record.fields.iter().zip(values) {
                encode(&field.schema, value, out)?;
            }
        }
        _ => return Err(malformed("a value does not match its schema")),
    }
    Ok(())
}

/// A bounds-checked read position over one buffer.
struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn is_done(&self) -> bool {
        self.pos == self.buf.len()
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|end| *end <= self.buf.len())
            .ok_or_else(|| malformed("truncated: the file ends inside a value"))?;
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    /// A zigzag varint. Ten bytes is the longest a 64-bit value can take,
    /// and the tenth byte may carry only the top bit.
    fn read_long(&mut self) -> Result<i64> {
        let mut shift = 0u32;
        let mut acc = 0u64;
        loop {
            let byte = self.take(1)?[0];
            if shift == 63 && byte & 0x7e != 0 {
                return Err(malformed("varint exceeds 64 bits"));
            }
            acc |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                break;
            }
            shift += 7;
            if shift > 63 {
                return Err(malformed("varint exceeds 64 bits"));
            }
        }
        Ok(((acc >> 1) as i64) ^ -((acc & 1) as i64))
    }

    /// A length-prefixed byte run. A negative or oversized length is refused
    /// before any allocation.
    fn read_bytes(&mut self) -> Result<&'a [u8]> {
        let len =
            usize::try_from(self.read_long()?).map_err(|_| malformed("negative byte length"))?;
        self.take(len)
    }

    fn read_string(&mut self) -> Result<String> {
        let bytes = self.read_bytes()?;
        String::from_utf8(bytes.to_vec()).map_err(|_| malformed("string is not UTF-8"))
    }
}

fn decode(schema: &Schema, cursor: &mut Cursor<'_>) -> Result<Value> {
    Ok(match schema {
        Schema::Null => Value::Null,
        Schema::Int => Value::Int(
            i32::try_from(cursor.read_long()?).map_err(|_| malformed("int out of range"))?,
        ),
        Schema::Long => Value::Long(cursor.read_long()?),
        Schema::String => Value::String(cursor.read_string()?),
        Schema::Union(branches) => {
            let index = usize::try_from(cursor.read_long()?)
                .map_err(|_| malformed("negative union branch"))?;
            let branch = branches
                .get(index)
                .ok_or_else(|| malformed(format_args!("union branch {index} out of range")))?;
            Value::Union(index, Box::new(decode(branch, cursor)?))
        }
        Schema::Record(record) => Value::Record(
            record
                .fields
                .iter()
                .map(|field| decode(&field.schema, cursor))
                .collect::<Result<Vec<_>>>()?,
        ),
    })
}

/// Encode `records` as one OCF file under `schema`, a record schema. `extra`
/// adds header metadata beyond `avro.schema` and `avro.codec`; `sync` is the
/// block sync marker the caller chose (random in production, fixed in tests).
pub(crate) fn write_container(
    schema: &Schema,
    extra: &[(&str, &[u8])],
    records: &[Value],
    sync: &[u8; SYNC_LEN],
) -> Result<Vec<u8>> {
    if !matches!(schema, Schema::Record(_)) {
        return Err(malformed("an OCF file's top-level schema must be a record"));
    }
    let schema_text = schema.header_text();
    let mut header: Vec<(&str, &[u8])> = vec![
        ("avro.schema", schema_text.as_bytes()),
        ("avro.codec", b"null"),
    ];
    header.extend_from_slice(extra);

    let mut out = Vec::new();
    out.extend_from_slice(&MAGIC);
    write_long(&mut out, length(header.len())?);
    for (key, value) in &header {
        write_bytes(&mut out, key.as_bytes())?;
        write_bytes(&mut out, value)?;
    }
    write_long(&mut out, 0);
    out.extend_from_slice(sync);

    for chunk in records.chunks(RECORDS_PER_BLOCK) {
        let mut data = Vec::new();
        for record in chunk {
            encode(schema, record, &mut data)?;
        }
        write_long(&mut out, length(chunk.len())?);
        write_bytes(&mut out, &data)?;
        out.extend_from_slice(sync);
    }
    Ok(out)
}

/// Decode an OCF file written under `schema`. The header must name exactly
/// that schema and the `null` codec, and every block must end on the file's
/// sync marker; anything else is a typed error.
pub(crate) fn read_container(bytes: &[u8], schema: &Schema) -> Result<Vec<Value>> {
    let mut cursor = Cursor::new(bytes);
    if cursor.take(MAGIC.len())? != MAGIC {
        return Err(malformed("not an Avro container file"));
    }
    let mut schema_seen = false;
    loop {
        let mut count = cursor.read_long()?;
        if count == 0 {
            break;
        }
        if count < 0 {
            // A negative count is followed by the block's byte size.
            count = count
                .checked_neg()
                .ok_or_else(|| malformed("header count"))?;
            cursor.read_long()?;
        }
        for _ in 0..count {
            let key = cursor.read_string()?;
            let value = cursor.read_bytes()?;
            match key.as_str() {
                "avro.schema" => {
                    if value != schema.header_text().as_bytes() {
                        return Err(malformed(
                            "the file's schema is not the expected Iceberg manifest schema",
                        ));
                    }
                    schema_seen = true;
                }
                "avro.codec" if value != b"null" => {
                    return Err(malformed("only the null codec is supported"));
                }
                _ => {}
            }
        }
    }
    if !schema_seen {
        return Err(malformed("the header names no schema"));
    }
    let sync = cursor.take(SYNC_LEN)?;

    let mut records = Vec::new();
    while !cursor.is_done() {
        let count = usize::try_from(cursor.read_long()?)
            .map_err(|_| malformed("negative block record count"))?;
        let data = cursor.read_bytes()?;
        // Every record of a manifest occupies at least one byte, so a count
        // beyond the block's size is a lie refused before any allocation.
        if count > data.len() {
            return Err(malformed("block record count exceeds its bytes"));
        }
        if cursor.take(SYNC_LEN)? != sync {
            return Err(malformed("block does not end on the file's sync marker"));
        }
        let mut block = Cursor::new(data);
        for _ in 0..count {
            records.push(decode(schema, &mut block)?);
        }
        if !block.is_done() {
            return Err(malformed("block holds bytes beyond its records"));
        }
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SYNC: [u8; SYNC_LEN] = *b"0123456789abcdef";

    fn schema() -> Schema {
        Schema::Record(Record {
            name: "sample",
            fields: vec![
                Field {
                    name: "id",
                    field_id: 1,
                    schema: Schema::Long,
                },
                Field {
                    name: "label",
                    field_id: 2,
                    schema: optional(Schema::String),
                },
                Field {
                    name: "count",
                    field_id: 3,
                    schema: Schema::Int,
                },
            ],
        })
    }

    fn record(id: i64, label: Option<&str>, count: i32) -> Value {
        Value::Record(vec![
            Value::Long(id),
            match label {
                Some(text) => Value::some(Value::String(text.to_owned())),
                None => Value::Union(0, Box::new(Value::Null)),
            },
            Value::Int(count),
        ])
    }

    #[test]
    fn zigzag_varints_match_the_avro_specification() {
        let encoded = |n: i64| {
            let mut out = Vec::new();
            write_long(&mut out, n);
            out
        };
        assert_eq!(encoded(0), vec![0x00]);
        assert_eq!(encoded(-1), vec![0x01]);
        assert_eq!(encoded(1), vec![0x02]);
        assert_eq!(encoded(64), vec![0x80, 0x01]);
        assert_eq!(encoded(i64::MIN).len(), 10);
        for n in [0, -1, 1, 63, -64, 1 << 40, i64::MIN, i64::MAX] {
            let bytes = encoded(n);
            assert_eq!(Cursor::new(&bytes).read_long().unwrap(), n);
        }
    }

    #[test]
    fn records_round_trip_through_a_container() {
        let records = vec![
            record(1, Some("alpha"), 7),
            record(-2, None, -3),
            record(i64::MAX, Some(""), i32::MIN),
        ];
        let bytes = write_container(&schema(), &[], &records, &SYNC).unwrap();
        assert_eq!(read_container(&bytes, &schema()).unwrap(), records);
    }

    #[test]
    fn an_empty_container_round_trips() {
        let bytes = write_container(&schema(), &[], &[], &SYNC).unwrap();
        assert!(read_container(&bytes, &schema()).unwrap().is_empty());
    }

    #[test]
    fn a_container_spanning_several_blocks_round_trips() {
        let records: Vec<Value> = (0..(RECORDS_PER_BLOCK as i64 * 2 + 5))
            .map(|i| record(i, Some("x"), 0))
            .collect();
        let bytes = write_container(&schema(), &[], &records, &SYNC).unwrap();
        assert_eq!(read_container(&bytes, &schema()).unwrap(), records);
    }

    #[test]
    fn a_foreign_schema_is_refused_not_misread() {
        let bytes = write_container(&schema(), &[], &[record(1, None, 1)], &SYNC).unwrap();
        let drifted = Schema::Record(Record {
            name: "sample",
            fields: vec![Field {
                name: "id",
                field_id: 1,
                schema: Schema::Long,
            }],
        });
        assert!(read_container(&bytes, &drifted).is_err());
    }

    #[test]
    fn a_value_that_does_not_match_its_schema_is_refused() {
        let wrong = Value::Record(vec![Value::String("1".into())]);
        assert!(write_container(&schema(), &[], &[wrong], &SYNC).is_err());
    }

    #[test]
    fn a_damaged_sync_marker_is_refused() {
        let mut bytes = write_container(&schema(), &[], &[record(1, None, 1)], &SYNC).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        assert!(read_container(&bytes, &schema()).is_err());
    }

    #[test]
    fn a_truncated_file_never_decodes_to_its_full_records() {
        // A prefix ending exactly after the header is a valid empty container,
        // so the reader cannot refuse it; the manifest-level length and count
        // checks in the iceberg module do. Here: no prefix yields both records.
        let bytes = write_container(
            &schema(),
            &[],
            &[record(1, Some("a"), 1), record(2, None, 2)],
            &SYNC,
        )
        .unwrap();
        for len in 0..bytes.len() {
            if let Ok(records) = read_container(&bytes[..len], &schema()) {
                assert!(
                    records.len() < 2,
                    "a {len}-byte prefix must not decode both records"
                );
            }
        }
    }

    #[test]
    fn a_block_count_beyond_its_bytes_is_refused_before_allocation() {
        // An empty container is exactly the header and its sync marker, so a
        // forged block appended to it claims billions of records in zero bytes.
        let mut bytes = write_container(&schema(), &[], &[], &SYNC).unwrap();
        write_long(&mut bytes, i64::from(i32::MAX));
        write_bytes(&mut bytes, &[]).unwrap();
        bytes.extend_from_slice(&SYNC);
        assert!(read_container(&bytes, &schema()).is_err());
    }
}
