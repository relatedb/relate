//! The row-group zone reader (ADR-0734 point 1): a column's min, max and
//! null-count cells read from the Vortex file's own statistics, one row per
//! row group — the node-10 spike's reader, ported. No data chunk is touched.
//! Split from the parent row-group module to keep it under the file-size
//! gate.

use arrow::array::{
    Array, BooleanArray, Float32Array, Float64Array, Int16Array, Int32Array, Int64Array, Int8Array,
    LargeStringArray, StringArray, StringViewArray, StructArray, UInt16Array, UInt32Array,
    UInt64Array, UInt8Array,
};
use relate_core::{Result, Value};

use vortex::array::arrays::struct_::{Struct, StructArrayExt};
use vortex::array::{MaskFuture, VortexSessionExecute};
use vortex::arrow::ExecuteArrowExt;
use vortex::file::VortexFile;
use vortex::io::runtime::BlockingRuntime;
use vortex::layout::layouts::zoned::Zoned;
use vortex::layout::LayoutReaderContext;
use vortex::session::VortexSession;

use super::super::vortex_error;
use super::GroupZone;

/// One zone cell at `row` of an Arrow array: the fixed-width pointers widened
/// to the engine's `Int` (a `U64` bound is the writer's unsigned spelling of
/// the same integer), floats, UTF-8, bools, and a `bounded_max` tuple's first
/// child (its bound). A null slot is the absent cell.
fn arrow_zone_value(array: &dyn Array, row: usize) -> Result<Option<Value>> {
    if array.is_null(row) {
        return Ok(None);
    }
    let any = array.as_any();
    macro_rules! int {
        ($($ty:ty),*) => {
            $(
                if let Some(a) = any.downcast_ref::<$ty>() {
                    return Ok(Some(Value::Int(a.value(row) as i64)));
                }
            )*
        };
    }
    int!(
        Int64Array,
        Int32Array,
        Int16Array,
        Int8Array,
        UInt64Array,
        UInt32Array,
        UInt16Array,
        UInt8Array
    );
    if let Some(a) = any.downcast_ref::<Float64Array>() {
        return Ok(Some(Value::Float(a.value(row))));
    }
    if let Some(a) = any.downcast_ref::<Float32Array>() {
        return Ok(Some(Value::Float(a.value(row) as f64)));
    }
    if let Some(a) = any.downcast_ref::<StringArray>() {
        return Ok(Some(Value::String(std::sync::Arc::from(a.value(row)))));
    }
    if let Some(a) = any.downcast_ref::<LargeStringArray>() {
        return Ok(Some(Value::String(std::sync::Arc::from(a.value(row)))));
    }
    if let Some(a) = any.downcast_ref::<StringViewArray>() {
        return Ok(Some(Value::String(std::sync::Arc::from(a.value(row)))));
    }
    if let Some(a) = any.downcast_ref::<BooleanArray>() {
        return Ok(Some(Value::Bool(a.value(row))));
    }
    // A `bounded_max` tuple's first child is the bound.
    if let Some(a) = any.downcast_ref::<StructArray>() {
        if let Some(child) = a.columns().first() {
            return arrow_zone_value(child.as_ref(), row);
        }
    }
    Err(vortex_error(format!(
        "a zone value of type {:?} is outside the promoted statistics — a broken zone table",
        array.data_type()
    )))
}

/// Read `column`'s zone table out of `vfile`'s own statistics: the min,
/// max and null_count cells, one row per row group. It walks to the column's
/// `Zoned` layout (slot 1 is the zone table, slot 0 the data), projects it,
/// and decodes the small zone struct — no data chunk is touched.
pub(super) fn group_stats<R: BlockingRuntime>(
    rt: &R,
    vfile: &VortexFile,
    column: &str,
) -> Result<Vec<GroupZone>> {
    use vortex::array::arrays::chunked::{Chunked, ChunkedArrayExt};

    // One zone column's cells, one per row group. The field is decoded to its
    // Arrow array in one bulk export and each row read from it — a per-row
    // `execute_scalar` probe re-prepares the chunk per cell, far more than the
    // tiny zone table costs.
    fn scalars(
        field: &vortex::array::ArrayRef,
        session: &VortexSession,
    ) -> Result<Vec<Option<Value>>> {
        let chunks: Vec<vortex::array::ArrayRef> = match field.as_opt::<Chunked>() {
            Some(chunked) => (0..chunked.nchunks())
                .map(|i| chunked.chunk(i).clone())
                .collect(),
            None => vec![field.clone()],
        };
        let mut out = Vec::new();
        let mut ctx = session.create_execution_ctx();
        for chunk in chunks {
            let arrow = chunk.execute_arrow(None, &mut ctx).map_err(vortex_error)?;
            for row in 0..arrow.len() {
                out.push(arrow_zone_value(arrow.as_ref(), row)?);
            }
        }
        Ok(out)
    }

    let root = vfile.footer().layout();
    // Slots are sparse (a nullable field may leave an empty slot), so match
    // the field by its slot name, never by the compacted child list.
    let col_slot = (0..root.nslots())
        .find(|&s| {
            root.slot_type(s)
                .is_some_and(|t| t.name().as_ref() == column)
        })
        .ok_or_else(|| vortex_error(format!("no column {column:?} in the part")))?;
    let col_layout = root
        .slot(col_slot)
        .map_err(vortex_error)?
        .ok_or_else(|| vortex_error(format!("no column {column:?} in the part")))?;
    // Depth-first to the column's zoned layout (the wrapper that owns the
    // zone table); the writer always puts one around a column's data.
    let mut zoned = None;
    let mut stack = vec![col_layout];
    while let Some(layout) = stack.pop() {
        if layout.as_opt::<Zoned>().is_some() {
            zoned = Some(layout);
            break;
        }
        if let Ok(children) = layout.children() {
            stack.extend(children);
        }
    }
    // A column the writer wholly constant-encoded carries no zone table; it
    // answers no summaries, so every reader folds it from its decoded values.
    let Some(zoned) = zoned else {
        return Ok(Vec::new());
    };
    // A zoned layout's slot 1 is its zone table; slot 0 is the data.
    let zones_layout = zoned
        .slot(1)
        .map_err(vortex_error)?
        .ok_or_else(|| vortex_error(format!("no zone table for {column:?}")))?;
    let reader = zones_layout
        .new_reader(
            "zones".into(),
            vfile.segment_source(),
            vfile.session(),
            &LayoutReaderContext::default(),
        )
        .map_err(vortex_error)?;
    let expr = vortex::expr::root()
        .bind(reader.dtype())
        .map_err(vortex_error)?;
    let mask = MaskFuture::new_true(reader.row_count() as usize);
    let fut = reader
        .projection_evaluation(&(0..reader.row_count()), &expr, mask)
        .map_err(vortex_error)?;
    let array = rt.block_on(fut).map_err(vortex_error)?;
    let view = array
        .as_opt::<Struct>()
        .ok_or_else(|| vortex_error(format!("the zone table of {column:?} is not a struct")))?;
    let zone = |needle: &str| -> Result<Vec<Option<Value>>> {
        // The stats are named after their aggregate (`vortex.bounded_max(64)`,
        // `vortex.min()`, `vortex.null_count()`); match the needle as a
        // substring, the one spelling the fixed- and variable-width writers
        // share.
        let name = view
            .names()
            .iter()
            .find(|name| name.as_ref().contains(needle))
            .ok_or_else(|| vortex_error(format!("no {needle} zone for {column:?}")))?
            .clone();
        let field = view.unmasked_field_by_name(name).map_err(vortex_error)?;
        scalars(field, vfile.session())
    };
    let mins = zone("min")?;
    let maxs = zone("max")?;
    let nulls = zone("null_count")?;
    mins.into_iter()
        .zip(maxs)
        .zip(nulls)
        .enumerate()
        .map(|(group, ((min, max), null))| {
            let null_count = match null {
                Some(Value::Int(count)) => u64::try_from(count).map_err(|_| {
                    vortex_error(format!("row group {group} has a negative null count"))
                })?,
                None => 0,
                Some(other) => {
                    return Err(vortex_error(format!(
                        "row group {group} null_count is {other:?}, not an integer"
                    )))
                }
            };
            Ok(GroupZone {
                min,
                max,
                null_count,
            })
        })
        .collect()
}
