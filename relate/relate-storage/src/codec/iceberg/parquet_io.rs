//! The Parquet data files of the two Iceberg tables (ADR-0829). One file
//! holds one chunk of rows under the table's Arrow schema ([`super::schema`]),
//! so each column carries its Iceberg field id. A property map is stored as
//! one cypher-json string per row, the same value conversion the JSON and
//! rkyv codecs use, so the values round-trip identically across codecs.

use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, Int64Array, Int64Builder, ListArray, ListBuilder, StringArray, StringBuilder,
};
use arrow::datatypes::SchemaRef;
use arrow::record_batch::RecordBatch;
use bytes::Bytes;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::arrow::ArrowWriter;
use parquet::basic::Compression;
use parquet::file::properties::WriterProperties;
use relate_core::{Error, Node, NodeId, PropertyMap, RelId, Relationship, Result};

use super::super::convert::{props_from_cypher_json, props_to_cypher_json};
use super::schema::{self, TableSchema};
use crate::storage_context;

fn parquet_error(error: impl std::fmt::Display) -> Error {
    Error::storage(format!("iceberg parquet data file: {error}"))
}

/// One Parquet file holding `batch`, under `schema`. Snappy, as the Parquet
/// codec's shards use; the writer is finished before its buffer is taken.
fn write_file(schema: SchemaRef, batch: &RecordBatch) -> Result<Vec<u8>> {
    let props = WriterProperties::builder()
        .set_compression(Compression::SNAPPY)
        .build();
    let mut writer =
        ArrowWriter::try_new(Vec::new(), schema, Some(props)).map_err(parquet_error)?;
    writer.write(batch).map_err(parquet_error)?;
    // `finish` writes the footer; the buffer is then the writer's whole output.
    writer.finish().map_err(parquet_error)?;
    Ok(std::mem::take(writer.inner_mut()))
}

fn properties_text(props: &PropertyMap, id: i64) -> Result<String> {
    let json = props_to_cypher_json(props)
        .map_err(|e| storage_context(e, format_args!("node/relationship {id}")))?;
    serde_json::to_string(&json).map_err(|e| Error::storage(e.to_string()))
}

fn decode_properties(text: &str, id: i64, value_encoding: u64) -> Result<Arc<PropertyMap>> {
    let map: serde_json::Map<String, serde_json::Value> = serde_json::from_str(text)
        .map_err(|e| Error::storage(format!("node/relationship {id} properties: {e}")))?;
    let props = props_from_cypher_json(&map, value_encoding)
        .map_err(|e| storage_context(e, format_args!("node/relationship {id}")))?;
    Ok(PropertyMap::share(props))
}

fn batch(table: &TableSchema, columns: Vec<ArrayRef>) -> Result<RecordBatch> {
    RecordBatch::try_new(Arc::clone(&table.arrow), columns).map_err(parquet_error)
}

/// The node table's data file for one chunk of nodes.
pub(crate) fn write_nodes(nodes: &[Node]) -> Result<Vec<u8>> {
    let table = schema::nodes();
    let mut ids = Int64Builder::with_capacity(nodes.len());
    let mut labels = ListBuilder::new(StringBuilder::new()).with_field(schema::label_element());
    let mut properties = StringBuilder::new();
    for node in nodes {
        ids.append_value(node.id);
        for label in node.labels.iter() {
            labels.values().append_value(label);
        }
        labels.append(true);
        properties.append_value(properties_text(&node.properties, node.id)?);
    }
    let columns: Vec<ArrayRef> = vec![
        Arc::new(ids.finish()),
        Arc::new(labels.finish()),
        Arc::new(properties.finish()),
    ];
    write_file(Arc::clone(&table.arrow), &batch(&table, columns)?)
}

/// The relationship table's data file for one chunk of relationships.
pub(crate) fn write_relationships(relationships: &[Relationship]) -> Result<Vec<u8>> {
    let table = schema::relationships();
    let mut ids = Int64Builder::with_capacity(relationships.len());
    let mut types = StringBuilder::new();
    let mut starts = Int64Builder::with_capacity(relationships.len());
    let mut ends = Int64Builder::with_capacity(relationships.len());
    let mut properties = StringBuilder::new();
    for rel in relationships {
        ids.append_value(rel.id);
        types.append_value(&rel.rel_type);
        starts.append_value(rel.start);
        ends.append_value(rel.end);
        properties.append_value(properties_text(&rel.properties, rel.id)?);
    }
    let columns: Vec<ArrayRef> = vec![
        Arc::new(ids.finish()),
        Arc::new(types.finish()),
        Arc::new(starts.finish()),
        Arc::new(ends.finish()),
        Arc::new(properties.finish()),
    ];
    write_file(Arc::clone(&table.arrow), &batch(&table, columns)?)
}

fn read_batches(bytes: Vec<u8>) -> Result<Vec<RecordBatch>> {
    let reader = ParquetRecordBatchReaderBuilder::try_new(Bytes::from(bytes))
        .map_err(parquet_error)?
        .build()
        .map_err(parquet_error)?;
    reader
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(parquet_error)
}

/// A named column of the expected array type. A missing or differently typed
/// column is a damaged file, refused by name.
fn column<'a, T: Array + 'static>(batch: &'a RecordBatch, name: &str) -> Result<&'a T> {
    batch
        .column_by_name(name)
        .and_then(|array| array.as_any().downcast_ref::<T>())
        .ok_or_else(|| {
            Error::storage(format!(
                "iceberg data file has no {name} column of the expected type"
            ))
        })
}

/// The one null policy of the codec's columns: every column is required, so a
/// null in any of them is a damaged file.
fn required(array: &dyn Array, name: &str) -> Result<()> {
    if array.null_count() > 0 {
        return Err(Error::storage(format!(
            "iceberg data file has nulls in the required column {name}"
        )));
    }
    Ok(())
}

/// Decode one node table data file under the store's value encoding.
pub(crate) fn read_nodes(bytes: Vec<u8>, value_encoding: u64) -> Result<Vec<Node>> {
    let mut nodes = Vec::new();
    for batch in read_batches(bytes)? {
        let ids = column::<Int64Array>(&batch, "id")?;
        let labels = column::<ListArray>(&batch, "labels")?;
        let properties = column::<StringArray>(&batch, "properties")?;
        required(ids, "id")?;
        required(labels, "labels")?;
        required(properties, "properties")?;
        for row in 0..batch.num_rows() {
            let id: NodeId = ids.value(row);
            let items = labels.value(row);
            let items = items
                .as_any()
                .downcast_ref::<StringArray>()
                .ok_or_else(|| Error::storage("iceberg labels hold no strings"))?;
            required(items, "labels element")?;
            let labels: Vec<String> = items.iter().flatten().map(str::to_owned).collect();
            nodes.push(Node {
                id,
                labels: Arc::new(labels),
                properties: decode_properties(properties.value(row), id, value_encoding)?,
            });
        }
    }
    Ok(nodes)
}

/// Decode one relationship table data file under the store's value encoding.
pub(crate) fn read_relationships(bytes: Vec<u8>, value_encoding: u64) -> Result<Vec<Relationship>> {
    let mut rels = Vec::new();
    for batch in read_batches(bytes)? {
        let ids = column::<Int64Array>(&batch, "id")?;
        let types = column::<StringArray>(&batch, "type")?;
        let starts = column::<Int64Array>(&batch, "start_id")?;
        let ends = column::<Int64Array>(&batch, "end_id")?;
        let properties = column::<StringArray>(&batch, "properties")?;
        required(ids, "id")?;
        required(types, "type")?;
        required(starts, "start_id")?;
        required(ends, "end_id")?;
        required(properties, "properties")?;
        for row in 0..batch.num_rows() {
            let id: RelId = ids.value(row);
            rels.push(Relationship {
                id,
                start: starts.value(row),
                end: ends.value(row),
                rel_type: types.value(row).to_owned(),
                properties: decode_properties(properties.value(row), id, value_encoding)?,
            });
        }
    }
    Ok(rels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_non_parquet_buffer_is_refused_by_name() {
        let err = read_nodes(b"not parquet at all".to_vec(), 2).unwrap_err();
        assert!(err.to_string().contains("iceberg parquet data file"));
    }
}
