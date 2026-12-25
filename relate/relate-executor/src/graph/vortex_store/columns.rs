//! The generic Vortex array plumbing the row-group reads share: the one
//! single-column projected read and the field/chunk decomposition of its
//! result. The columns are bound and optimized by [`bind_column`] once per
//! table and cached there, so a group read scans with a prepared projection
//! instead of re-binding one per call (ADR-0734's row-read item).

use relate_core::{Error, Result};

use super::vortex_error;
use vortex::array::arrays::struct_::{Struct, StructArrayExt};
use vortex::array::ArrayRef;
use vortex::expr::BoundExpression;
use vortex::file::VortexFile;
use vortex::io::runtime::BlockingRuntime;

/// Bind `name`'s single-column projection against the file's dtype and
/// optimize it: the prepared projection every read of that column scans
/// with.
pub(super) fn bind_column(vfile: &VortexFile, name: &str) -> Result<BoundExpression> {
    use vortex::expr::col;
    col(name)
        .bind(vfile.dtype())
        .map_err(vortex_error)?
        .optimize_recursive()
        .map_err(vortex_error)
}

/// One single-column read of an optional row range with a prepared
/// projection — the row-group table's group and span reads
/// (ADR-0734): `None` reads the whole column. A failure is a typed storage
/// error — the caller either propagates it or declines the read; nothing
/// here panics on the user read path.
pub(super) fn projected_in<R: BlockingRuntime>(
    rt: &R,
    vfile: &VortexFile,
    projection: &BoundExpression,
    name: &str,
    rows: Option<std::ops::Range<u64>>,
) -> Result<ArrayRef> {
    use vortex::array::stream::ArrayStreamExt;
    let want = projection.dtype().clone();
    // The scan-with-projection idiom the lab store's `scan` wrapper
    // spells (ported for this module's one single-column read).
    let arr = rt
        .block_on(async {
            let mut b = vfile.scan()?.with_projection(projection.clone());
            if let Some(range) = rows {
                b = b.with_row_range(range);
            }
            b.into_array_stream()?.read_all().await
        })
        .map_err(vortex_error)?;
    if arr.as_opt::<Struct>().is_none() && *arr.dtype() != want {
        return Err(Error::storage(format!(
            "projected scan of {name} yielded {} instead of the column",
            arr.dtype()
        )));
    }
    field_of(arr, name)
}

/// The one field extraction: a struct array yields its named field (an
/// absent name is a typed storage error); a plain array IS the column and
/// `name` is not consulted.
fn field_of(array: ArrayRef, name: &str) -> Result<ArrayRef> {
    match array.as_opt::<Struct>() {
        Some(view) => Ok(view
            .unmasked_field_by_name(name)
            .map_err(vortex_error)?
            .clone()),
        None => Ok(array),
    }
}

/// The one chunk decomposition of a column array (the lab store's
/// `chunks`, ported).
pub(super) fn chunks(field: &ArrayRef) -> Vec<ArrayRef> {
    use vortex::array::arrays::chunked::{Chunked, ChunkedArrayExt};
    match field.as_opt::<Chunked>() {
        Some(chunked) => (0..chunked.nchunks())
            .map(|i| chunked.chunk(i).clone())
            .collect(),
        None => vec![field.clone()],
    }
}
