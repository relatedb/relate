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

/// One table column, declared once and projected to both Arrow and Iceberg.
struct Column {
    name: &'static str,
    id: i64,
    kind: ColumnKind,
}

enum ColumnKind {
    Long,
    String,
    StringList { element_id: i64 },
}

impl Column {
    fn arrow(&self) -> Field {
        let data_type = match self.kind {
            ColumnKind::Long => DataType::Int64,
            ColumnKind::String => DataType::Utf8,
            ColumnKind::StringList { element_id } => {
                DataType::List(Arc::new(arrow_field("element", DataType::Utf8, element_id)))
            }
        };
        arrow_field(self.name, data_type, self.id)
    }

    fn iceberg(&self) -> Value {
        let ty = match self.kind {
            ColumnKind::Long => json!("long"),
            ColumnKind::String => json!("string"),
            ColumnKind::StringList { element_id } => json!({
                "type": "list",
                "element-id": element_id,
                "element": "string",
                "element-required": true,
            }),
        };
        json!({ "id": self.id, "name": self.name, "required": true, "type": ty })
    }

    fn max_id(&self) -> i64 {
        match self.kind {
            ColumnKind::StringList { element_id } => self.id.max(element_id),
            ColumnKind::Long | ColumnKind::String => self.id,
        }
    }
}

fn table_schema(columns: &[Column]) -> TableSchema {
    let arrow = Arc::new(ArrowSchema::new(
        columns.iter().map(Column::arrow).collect::<Vec<_>>(),
    ));
    let iceberg = json!({
        "type": "struct",
        "schema-id": 0,
        "fields": columns.iter().map(Column::iceberg).collect::<Vec<_>>(),
    });
    let last_column_id = columns.iter().map(Column::max_id).max().unwrap_or(0);
    TableSchema {
        arrow,
        iceberg,
        last_column_id,
    }
}

/// The node table: `id`, `labels` and `properties` (ADR-0829).
pub(crate) fn nodes() -> TableSchema {
    table_schema(&[
        Column {
            name: "id",
            id: 1,
            kind: ColumnKind::Long,
        },
        Column {
            name: "labels",
            id: 2,
            kind: ColumnKind::StringList {
                element_id: LABEL_ELEMENT_ID,
            },
        },
        Column {
            name: "properties",
            id: 4,
            kind: ColumnKind::String,
        },
    ])
}

/// The relationship table: `id`, `type`, `start_id`, `end_id` and
/// `properties` (ADR-0829).
pub(crate) fn relationships() -> TableSchema {
    table_schema(&[
        Column {
            name: "id",
            id: 1,
            kind: ColumnKind::Long,
        },
        Column {
            name: "type",
            id: 2,
            kind: ColumnKind::String,
        },
        Column {
            name: "start_id",
            id: 3,
            kind: ColumnKind::Long,
        },
        Column {
            name: "end_id",
            id: 4,
            kind: ColumnKind::Long,
        },
        Column {
            name: "properties",
            id: 5,
            kind: ColumnKind::String,
        },
    ])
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
}
