//! The one decoded group column (ADR-0734 point 4): a row group's decoded
//! values and its statistics zone built into a typed [`Column`] — the shape
//! the group cache holds and the batched read and streamed builder gather
//! from.
//!
//! The decode is a bulk Arrow export of the group's decoded array, read
//! straight into the column's typed buffer (ADR-0734's typed group decode):
//! the physical Vortex array is exported to its Arrow array once and the
//! buffer's slots are copied into `ColumnData`, never an `execute_scalar` +
//! `Value` per row.

use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef as ArrowArrayRef, BooleanArray, Float32Array, Float64Array, Int16Array,
    Int32Array, Int64Array, Int8Array, LargeStringArray, StringArray, StringViewArray, UInt16Array,
    UInt32Array, UInt64Array, UInt8Array,
};
use relate_core::{Error, Result};
use vortex::array::{ArrayRef, VortexSessionExecute};
use vortex::arrow::ExecuteArrowExt;
use vortex::session::VortexSession;

use crate::exec::chunk::{Column, ColumnData, ColumnZone, NullBitmap};

use super::super::row_group::{GroupZone, PromotedKind};
use super::super::vortex_error;

/// Build one decoded group column: the typed buffer read from the group's
/// decoded `array` (bulk Arrow export), the null bitmap from the same array,
/// and the zone from the file's statistics rather than a fold. `first` is the
/// group's offset inside the chunk the array covers, `rows` its row count; a
/// statistic-free column (a wholly-encoded constant) folds its zone instead.
pub(super) fn build_column(
    kind: PromotedKind,
    array: &ArrayRef,
    first: usize,
    rows: usize,
    zone: Option<&GroupZone>,
    session: &VortexSession,
) -> Result<Column> {
    let mut ctx = session.create_execution_ctx();
    let arrow = array
        .clone()
        .execute_arrow(None, &mut ctx)
        .map_err(vortex_error)?;
    let arrow = arrow.slice(first, rows);
    let mut nulls = NullBitmap::new(rows);
    let data = match kind {
        PromotedKind::Int => ColumnData::Int(read_ints(&arrow, rows, kind)?),
        PromotedKind::Float => ColumnData::Float(read_floats(&arrow, rows, kind)?),
        PromotedKind::Utf8 => ColumnData::Utf8(read_utf8(&arrow, rows, kind)?),
        PromotedKind::Bool => ColumnData::Bool(read_bools(&arrow, rows, kind)?),
    };
    for row in 0..rows {
        if arrow.is_null(row) {
            nulls.set(row);
        }
    }
    Ok(match zone {
        Some(zone) => {
            let zone = ColumnZone::from_stats(zone.null_count, zone.min.clone(), zone.max.clone());
            Column::from_parts_with_zone(nulls, data, zone)
        }
        None => Column::from_parts(nulls, data),
    })
}

/// The integer buffer: the writer narrows an Int column into its compressed
/// physical width (a bit-packed `U16`, a FastLanes integer, …), so the Arrow
/// export is read at whichever integer width it lands on and widened — the
/// encodings are lossless, so the widening is exact.
fn read_ints(arrow: &ArrowArrayRef, rows: usize, kind: PromotedKind) -> Result<Vec<i64>> {
    let any = arrow.as_any();
    macro_rules! widen {
        ($($width:ty),*) => {
            $(
                if let Some(array) = any.downcast_ref::<$width>() {
                    return Ok((0..rows).map(|row| array.value(row) as i64).collect());
                }
            )*
        };
    }
    widen!(
        Int64Array,
        Int32Array,
        Int16Array,
        Int8Array,
        UInt64Array,
        UInt32Array,
        UInt16Array,
        UInt8Array
    );
    Err(broken_column(kind, arrow.data_type().to_string()))
}

/// The float buffer, read at whichever float width the column decoded to.
fn read_floats(arrow: &ArrowArrayRef, rows: usize, kind: PromotedKind) -> Result<Vec<f64>> {
    let any = arrow.as_any();
    if let Some(array) = any.downcast_ref::<Float64Array>() {
        return Ok((0..rows).map(|row| array.value(row)).collect());
    }
    if let Some(array) = any.downcast_ref::<Float32Array>() {
        return Ok((0..rows).map(|row| array.value(row) as f64).collect());
    }
    Err(broken_column(kind, arrow.data_type().to_string()))
}

/// The string buffer: each slot's text shared as an `Arc<str>`, the null
/// placeholder left for the bitmap to cover.
fn read_utf8(arrow: &ArrowArrayRef, rows: usize, kind: PromotedKind) -> Result<Vec<Arc<str>>> {
    let any = arrow.as_any();
    if let Some(array) = any.downcast_ref::<StringArray>() {
        return Ok((0..rows).map(|row| Arc::from(array.value(row))).collect());
    }
    if let Some(array) = any.downcast_ref::<LargeStringArray>() {
        return Ok((0..rows).map(|row| Arc::from(array.value(row))).collect());
    }
    if let Some(array) = any.downcast_ref::<StringViewArray>() {
        return Ok((0..rows).map(|row| Arc::from(array.value(row))).collect());
    }
    Err(broken_column(kind, arrow.data_type().to_string()))
}

/// The bool buffer.
fn read_bools(arrow: &ArrowArrayRef, rows: usize, kind: PromotedKind) -> Result<Vec<bool>> {
    let any = arrow.as_any();
    if let Some(array) = any.downcast_ref::<BooleanArray>() {
        return Ok((0..rows).map(|row| array.value(row)).collect());
    }
    Err(broken_column(kind, arrow.data_type().to_string()))
}

/// A decoded array that does not fit the column's promoted type: a broken
/// column, never a silent coercion.
fn broken_column(kind: PromotedKind, found: String) -> Error {
    Error::storage(format!(
        "a {kind:?} column decoded as {found} — a broken column"
    ))
}
