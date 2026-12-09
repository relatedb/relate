//! The one decoded group column (ADR-0734 point 4): a row group's decoded
//! values and its statistics zone built into a typed [`Column`] — the shape
//! the group cache holds and the batched read and streamed builder gather
//! from.

use std::sync::Arc;

use relate_core::{Error, Result, Value};

use crate::exec::chunk::{Column, ColumnData, ColumnZone, NullBitmap};

use super::super::row_group::{GroupZone, PromotedKind};

/// Build one decoded group column: the typed buffer and null bitmap from the
/// decoded values, the zone from the file's statistics rather than a fold.
pub(super) fn build_column(
    kind: PromotedKind,
    values: &[Option<Value>],
    zone: &GroupZone,
) -> Result<Column> {
    let mut nulls = NullBitmap::new(values.len());
    let data = match kind {
        PromotedKind::Int => {
            let mut buffer = Vec::with_capacity(values.len());
            for (row, value) in values.iter().enumerate() {
                match value {
                    Some(Value::Int(int)) => buffer.push(*int),
                    None => {
                        nulls.set(row);
                        buffer.push(0);
                    }
                    Some(other) => return Err(broken_column("Int", row, other)),
                }
            }
            ColumnData::Int(buffer)
        }
        PromotedKind::Float => {
            let mut buffer = Vec::with_capacity(values.len());
            for (row, value) in values.iter().enumerate() {
                match value {
                    Some(Value::Float(float)) => buffer.push(*float),
                    None => {
                        nulls.set(row);
                        buffer.push(0.0);
                    }
                    Some(other) => return Err(broken_column("Float", row, other)),
                }
            }
            ColumnData::Float(buffer)
        }
        PromotedKind::Utf8 => {
            let mut buffer = Vec::with_capacity(values.len());
            for (row, value) in values.iter().enumerate() {
                match value {
                    Some(Value::String(text)) => buffer.push(Arc::clone(text)),
                    None => {
                        nulls.set(row);
                        buffer.push(Arc::from(""));
                    }
                    Some(other) => return Err(broken_column("Utf8", row, other)),
                }
            }
            ColumnData::Utf8(buffer)
        }
        PromotedKind::Bool => {
            let mut buffer = Vec::with_capacity(values.len());
            for (row, value) in values.iter().enumerate() {
                match value {
                    Some(Value::Bool(flag)) => buffer.push(*flag),
                    None => {
                        nulls.set(row);
                        buffer.push(false);
                    }
                    Some(other) => return Err(broken_column("Bool", row, other)),
                }
            }
            ColumnData::Bool(buffer)
        }
    };
    let zone = ColumnZone::from_stats(zone.null_count, zone.min.clone(), zone.max.clone());
    Ok(Column::from_parts_with_zone(nulls, data, zone))
}

/// A decoded value that does not fit the column's promoted type: a broken
/// column, never a silent coercion.
fn broken_column(kind: &str, row: usize, value: &Value) -> Error {
    Error::storage(format!(
        "a {kind} column decoded {value:?} in row {row} — a broken column"
    ))
}
