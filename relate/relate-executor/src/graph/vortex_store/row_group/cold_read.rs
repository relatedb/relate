//! The synchronous cold read (ADR-0734's synchronous cold-read item): a cold
//! whole-node read and a cold batch span decode the addressed rows straight
//! from the compressed row-group block, never a Vortex scan. Each promoted
//! column's chunk leaf is resolved once at seal, so a read requests the leaf's
//! segment (synchronous for the in-memory file buffer) and decodes its
//! serialized array — no scan builder, split, spawned task, projection
//! evaluation or re-bound expression per call. The decoded array is cached per
//! `(part, column, group)` by the column source and exported to the typed
//! buffer a cell reads index, so a repeat read of the same group re-uses the
//! decode instead of re-parsing the flatbuffer and re-decoding its statistics.
//! Split from the parent to keep it under the file-size gate.

use relate_core::Result;

use vortex::array::serde::SerializedArray;
use vortex::array::ArrayRef;
use vortex::dtype::DType;
use vortex::file::VortexFile;
use vortex::io::runtime::BlockingRuntime;
use vortex::layout::layouts::chunked::Chunked;
use vortex::layout::layouts::flat::{Flat, FlatLayout};
use vortex::layout::layouts::zoned::Zoned;
use vortex::layout::segments::SegmentSource;
use vortex::layout::{Layout, LayoutRef, VTable};

use super::super::vortex_error;
use super::{GroupMeta, PromotedKind, RowGroupTable};

/// A row group's serialized-array flat leaf and its first row inside that leaf
/// (ADR-0734's synchronous cold read): the writer coalesces chunks, so one
/// chunk can hold several engine row groups and a group's rows start at its
/// offset within the chunk.
pub(super) struct RowLeaf {
    layout: FlatLayout,
    pub(super) offset: u64,
}

impl RowGroupTable {
    /// The position of promoted column `name` in this part's write order.
    pub(in crate::graph::vortex_store) fn column_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|(column, _)| column == name)
    }

    /// The decoded reader for the `index`th column's row group: the chunk's
    /// serialized-array flat leaf parsed and decoded once (ADR-0734's
    /// synchronous cold read). `None` when the chunk is not one serialized
    /// array — a dictionary's separate codes and values are two leaves — so the
    /// caller's span scan answers it instead.
    pub(in crate::graph::vortex_store) fn leaf_array(
        &self,
        index: usize,
        group: usize,
    ) -> Result<Option<ArrayRef>> {
        let Some(leaf) = self
            .leaves
            .get(index)
            .and_then(|groups| groups.get(group))
            .and_then(Option::as_ref)
        else {
            return Ok(None);
        };
        let layout = &leaf.layout;
        let segment = self
            .rt
            .block_on(self.vfile.segment_source().request(layout.segment_id()))
            .map_err(vortex_error)?;
        let serialized = match layout.array_tree() {
            Some(tree) => SerializedArray::from_flatbuffer_and_segment(tree.clone(), segment),
            None => SerializedArray::try_from(segment),
        }
        .map_err(vortex_error)?;
        let array = serialized
            .decode(
                layout.dtype(),
                layout.row_count() as usize,
                layout.array_ctx(),
                &self.session,
            )
            .map_err(vortex_error)?;
        Ok(Some(array))
    }
}

/// The chunk's one serialized-array flat leaf, when the chunk IS one array —
/// exactly one flat leaf spanning every chunk row. `None` for a multi-leaf
/// chunk (a dictionary's separate codes and values), which the span read
/// answers instead.
fn single_flat(chunk: &LayoutRef, chunk_rows: u64) -> Option<FlatLayout> {
    let mut found: Option<FlatLayout> = None;
    let mut stack = vec![std::sync::Arc::<dyn vortex::layout::DynLayout>::clone(
        chunk,
    )];
    while let Some(node) = stack.pop() {
        if let Some(flat) = node.as_opt::<Flat>() {
            if found.is_some() {
                return None;
            }
            found = Some(flat.clone());
            continue;
        }
        if let Ok(children) = node.children() {
            stack.extend(children);
        }
    }
    found.filter(|flat| flat.row_count() == chunk_rows)
}

/// Whether a chunk leaf's logical dtype is the promoted column's kind. The
/// writer may narrow a column's physical type (a bit-packed integer, an ALP
/// integer), but never into another logical family: a dictionary-encoded
/// Utf8 column's code leaf is a `Primitive(U16)` whose values live in a
/// second leaf the traversal may not reach, so a leaf of the wrong family is
/// not the column's value leaf — the span read answers that chunk instead of
/// the block reader failing the column's type check on a code.
fn kind_matches(kind: PromotedKind, dtype: &DType) -> bool {
    match kind {
        PromotedKind::Int => matches!(dtype, DType::Primitive(ptype, _) if ptype.is_int()),
        PromotedKind::Float => matches!(dtype, DType::Primitive(ptype, _) if ptype.is_float()),
        PromotedKind::Bool => matches!(dtype, DType::Bool(_)),
        PromotedKind::Utf8 => matches!(dtype, DType::Utf8(_)),
    }
}

/// Each promoted column's per-group serialized-array flat leaf, in group order
/// (ADR-0734's synchronous cold read): the writer coalesces chunks, so a row
/// group's leaf is the chunk that holds its rows and the group's offset is its
/// first row inside that chunk. A shape that breaks that mapping — a chunk
/// smaller than a row group — is a typed storage error, never a silently wrong
/// row.
pub(super) fn chunk_leaves(
    vfile: &VortexFile,
    columns: &[(String, PromotedKind)],
    groups: &[GroupMeta],
) -> Result<Vec<Vec<Option<RowLeaf>>>> {
    let root = vfile.footer().layout();
    let mut leaves = Vec::with_capacity(columns.len());
    for (name, kind) in columns {
        let column = (0..root.nslots())
            .find(|&slot| {
                root.slot_type(slot)
                    .is_some_and(|kind| kind.name().as_ref() == name.as_str())
            })
            .and_then(|slot| root.slot(slot).ok().flatten())
            .ok_or_else(|| vortex_error(format!("no column {name:?} in the part")))?;
        // A zoned column's slot 0 is its data, slot 1 its zone table (the
        // zone read shares that layout). Take the data path so a zone table's
        // nested layouts are never mistaken for the column's chunks.
        let data = match column.as_opt::<Zoned>() {
            Some(zoned) => zoned
                .slot(0)
                .map_err(vortex_error)?
                .ok_or_else(|| vortex_error(format!("column {name:?} has no data slot")))?,
            None => column,
        };
        // A row-block-written column is chunked; a part small enough to be a
        // single chunk carries the leaf directly.
        let chunks = match find_layout::<Chunked>(&data, vfile.row_count()) {
            Some(chunked) => chunked.to_layout().children().map_err(vortex_error)?,
            None => vec![data],
        };
        // Each chunk's absolute first row, so a row group's leaf is the chunk
        // that holds its rows and its offset is the group's first row inside it.
        let mut starts = Vec::with_capacity(chunks.len() + 1);
        starts.push(0u64);
        for chunk in &chunks {
            let next = starts.last().copied().unwrap_or(0) + chunk.row_count();
            starts.push(next);
        }
        let mut per_group = Vec::with_capacity(groups.len());
        for meta in groups {
            let first = meta.first_row as u64;
            let end = first + meta.rows as u64;
            let index = starts.partition_point(|&start| start <= first) - 1;
            let chunk_rows = starts[index + 1] - starts[index];
            if end > starts[index + 1] {
                return Err(vortex_error(format!(
                    "a {name:?} row group spans chunks — a chunk smaller than a row group"
                )));
            }
            // Only a chunk that IS one serialized array (one flat leaf over the
            // whole chunk, of the column's logical family) decodes from the
            // block; a dictionary or other multi-leaf chunk declines and the
            // span read answers it.
            let leaf = single_flat(&chunks[index], chunk_rows)
                .filter(|layout| kind_matches(*kind, layout.dtype()))
                .map(|layout| RowLeaf {
                    layout,
                    offset: first - starts[index],
                });
            per_group.push(leaf);
        }
        leaves.push(per_group);
    }
    Ok(leaves)
}

/// The first layout of vtable `V` with `rows` rows in `layout`'s depth-first
/// traversal — the data path of a column, never a nested zone or statistics
/// layout of a different row count.
fn find_layout<V: VTable>(layout: &LayoutRef, rows: u64) -> Option<Layout<V>> {
    let mut stack = vec![std::sync::Arc::<dyn vortex::layout::DynLayout>::clone(
        layout,
    )];
    while let Some(node) = stack.pop() {
        if let Some(found) = node.as_opt::<V>() {
            if found.row_count() == rows {
                return Some(found.clone());
            }
        }
        if let Ok(children) = node.children() {
            stack.extend(children);
        }
    }
    None
}
