//! The two tables' fixed schemas (ADR-0829): the Arrow schema each Parquet
//! data file is written under, and the Iceberg schema the table metadata
//! carries. Both name the same columns with the same Iceberg field ids. The
//! Arrow field ids travel in the `PARQUET:field_id` metadata, which is how
//! an Iceberg reader matches a Parquet column to its table column.

use std::collections::HashMap;
use std::sync::Arc;

use arrow::datatypes::{DataType, Field, Schema as ArrowSchema};
use serde_json::{json, Value};

/// The Arrow field metadata key the Parquet writer reads as the column's
/// field id.
pub(crate) const FIELD_ID_KEY: &str = "PARQUET:field_id";

/// One table's schemas: the Arrow schema of its data files and the Iceberg
/// schema its metadata document carries.
pub(crate) struct TableSchema {
    pub(crate) arrow: Arc<ArrowSchema>,
    pub(crate) iceberg: Value,
    pub(crate) last_column_id: i64,
}

fn arrow_field(name: &str, data_type: DataType, field_id: i64) -> Field {
    Field::new(name, data_type, false).with_metadata(HashMap::from([(
        FIELD_ID_KEY.to_owned(),
        field_id.to_string(),
    )]))
}

/// The labels column's element field, carrying Iceberg element id 3. The
/// list builder and the node schema both take it from here, so they agree on
/// the field exactly.
pub(crate) fn label_element() -> Arc<Field> {
    Arc::new(arrow_field("element", DataType::Utf8, LABEL_ELEMENT_ID))
}

const LABEL_ELEMENT_ID: i64 = 3;

fn iceberg_field(id: i64, name: &str, ty: Value) -> Value {
    json!({ "id": id, "name": name, "required": true, "type": ty })
}

fn iceberg_struct(fields: Vec<Value>) -> Value {
    json!({ "type": "struct", "schema-id": 0, "fields": fields })
}

/// The node table: `id`, `labels` and `properties` (ADR-0829).
pub(crate) fn nodes() -> TableSchema {
    let labels = DataType::List(label_element());
    TableSchema {
        arrow: Arc::new(ArrowSchema::new(vec![
            arrow_field("id", DataType::Int64, 1),
            arrow_field("labels", labels, 2),
            arrow_field("properties", DataType::Utf8, 4),
        ])),
        iceberg: iceberg_struct(vec![
            iceberg_field(1, "id", json!("long")),
            iceberg_field(
                2,
                "labels",
                json!({
                    "type": "list",
                    "element-id": LABEL_ELEMENT_ID,
                    "element": "string",
                    "element-required": true,
                }),
            ),
            iceberg_field(4, "properties", json!("string")),
        ]),
        last_column_id: 4,
    }
}

/// The relationship table: `id`, `type`, `start_id`, `end_id` and
/// `properties` (ADR-0829).
pub(crate) fn relationships() -> TableSchema {
    TableSchema {
        arrow: Arc::new(ArrowSchema::new(vec![
            arrow_field("id", DataType::Int64, 1),
            arrow_field("type", DataType::Utf8, 2),
            arrow_field("start_id", DataType::Int64, 3),
            arrow_field("end_id", DataType::Int64, 4),
            arrow_field("properties", DataType::Utf8, 5),
        ])),
        iceberg: iceberg_struct(vec![
            iceberg_field(1, "id", json!("long")),
            iceberg_field(2, "type", json!("string")),
            iceberg_field(3, "start_id", json!("long")),
            iceberg_field(4, "end_id", json!("long")),
            iceberg_field(5, "properties", json!("string")),
        ]),
        last_column_id: 5,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_arrow_column_carries_its_iceberg_field_id() {
        for table in [nodes(), relationships()] {
            for field in table.arrow.fields() {
                let id = field
                    .metadata()
                    .get(FIELD_ID_KEY)
                    .expect("every column carries a field id");
                assert!(id.parse::<i64>().is_ok());
            }
        }
    }

    #[test]
    fn the_iceberg_schema_names_the_same_field_ids_as_the_arrow_schema() {
        for table in [nodes(), relationships()] {
            let iceberg_ids: Vec<i64> = table.iceberg["fields"]
                .as_array()
                .expect("fields")
                .iter()
                .map(|field| field["id"].as_i64().expect("id"))
                .collect();
            let arrow_ids: Vec<i64> = table
                .arrow
                .fields()
                .iter()
                .map(|field| field.metadata()[FIELD_ID_KEY].parse().expect("numeric id"))
                .collect();
            assert_eq!(iceberg_ids, arrow_ids);
            assert_eq!(
                table.last_column_id,
                *iceberg_ids.iter().max().expect("ids")
            );
        }
    }
}
