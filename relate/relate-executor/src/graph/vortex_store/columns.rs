//! The generic Vortex array plumbing the row-group reads share: the one
//! single-column projected read and the field/chunk decomposition of its
//! result.

use relate_core::{Error, Result};

use super::vortex_error;
use vortex::array::arrays::struct_::{Struct, StructArrayExt};
use vortex::array::ArrayRef;
use vortex::file::VortexFile;
use vortex::io::runtime::BlockingRuntime;

/// The module's one single-column read over an optional row range — the
/// row-group table's per-group read (ADR-0734): `None` reads the whole
/// column. A failure is a typed storage error — the caller either
/// propagates it or declines the read; nothing here panics on the user
/// read path.
pub(super) fn projected_in<R: BlockingRuntime>(
    rt: &R,
    vfile: &VortexFile,
    name: &str,
    rows: Option<std::ops::Range<u64>>,
) -> Result<ArrayRef> {
    use vortex::array::stream::ArrayStreamExt;
    use vortex::expr::{col, BoundExpression};
    let projection: BoundExpression = col(name)
        .bind(vfile.dtype())
        .map_err(vortex_error)?
        .optimize_recursive()
        .map_err(vortex_error)?;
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

/// One row range read of the whole row: `root()` projects the id column
/// beside every promoted column, so a whole-node read decodes its K cells in
/// one scan instead of one per key (ADR-0734's whole-node item). Answers the
/// named columns' arrays, in `names` order.
pub(super) fn row_fields<R: BlockingRuntime>(
    rt: &R,
    vfile: &VortexFile,
    rows: std::ops::Range<u64>,
    names: &[&str],
) -> Result<Vec<ArrayRef>> {
    use vortex::array::stream::ArrayStreamExt;
    use vortex::expr::{root, BoundExpression};
    if names.is_empty() {
        return Ok(Vec::new());
    }
    #[cfg(test)]
    note_promoted_scan();
    let projection: BoundExpression = root()
        .bind(vfile.dtype())
        .map_err(vortex_error)?
        .optimize_recursive()
        .map_err(vortex_error)?;
    let arr = rt
        .block_on(async {
            vfile
                .scan()?
                .with_projection(projection)
                .with_row_range(rows)
                .into_array_stream()?
                .read_all()
                .await
        })
        .map_err(vortex_error)?;
    let Some(view) = arr.as_opt::<Struct>() else {
        return Err(Error::storage(
            "a whole-row scan yielded no struct array — a broken read",
        ));
    };
    names
        .iter()
        .map(|name| {
            view.unmasked_field_by_name(*name)
                .cloned()
                .map_err(vortex_error)
        })
        .collect()
}

// The promoted-column scan tally: how many projected reads decoded promoted
// cells (the whole-node read's one scan-per-part shape, never one per key).
#[cfg(test)]
thread_local! {
    static PROMOTED_SCANS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Take (and clear) the promoted-column scan tally.
#[cfg(test)]
pub(in crate::graph::vortex_store) fn take_promoted_scans() -> u64 {
    PROMOTED_SCANS.with(|scans| scans.replace(0))
}

/// Note one promoted-column scan — the row-group reads call this, never the
/// id column's metadata decode.
#[cfg(test)]
pub(in crate::graph::vortex_store) fn note_promoted_scan() {
    PROMOTED_SCANS.with(|scans| scans.set(scans.get() + 1));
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
