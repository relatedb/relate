//! The graph back to file text. Every node and relationship is matched to
//! the row it decoded from: a node by its key, a relationship by its ends.
//! What differs becomes cell writes on kept rows, deleted rows and
//! appended rows, which each table view turns into minimal edits; the
//! edited files must decode back to the graph before the patch is
//! answered.

mod doc;
mod plan;
mod readback;
mod render;
mod text;

use std::collections::HashMap;

use relate_model::folder_codec::{CodecError, EncodeGraph, FolderFile, FolderPatch, NodeKey};
use relate_model::CypherValue;

use crate::declared::{same, Declared};
use crate::decode::{Model, Props, Scope};
use crate::path::Seg;
use crate::refuse;
use crate::rows::{sources, Source};
use crate::table::Table;

/// What an edit does to one cell.
pub(crate) enum CellEdit<'m> {
    Keep,
    Clear,
    Set {
        value: CypherValue,
        declared: &'m Declared,
    },
}

impl CellEdit<'_> {
    /// The value the cell is set to; `None` when it is kept or cleared.
    pub fn value(&self) -> Option<&CypherValue> {
        match self {
            CellEdit::Set { value, .. } => Some(value),
            CellEdit::Keep | CellEdit::Clear => None,
        }
    }
}

/// One edit per table column.
pub(crate) type Cells<'m> = Vec<CellEdit<'m>>;

pub(crate) enum RowChange<'m> {
    Keep,
    Write(Cells<'m>),
    Delete,
}

pub(crate) struct NewRow<'m> {
    pub table: usize,
    pub cells: Cells<'m>,
}

/// A new row, and the source it goes in.
pub(crate) struct Append<'m> {
    pub row: NewRow<'m>,
    pub source: usize,
}

pub(crate) struct Changes<'m> {
    /// One change per model row.
    pub rows: Vec<RowChange<'m>>,
    pub appends: Vec<Append<'m>>,
    /// Per model group, the indices into `appends` targeting it.
    pub by_group: Vec<Vec<usize>>,
}

/// A row the edits write: a model row, or an appended one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Slot {
    Row(usize),
    New(usize),
}

/// Every kept and new document row's concrete path after the edits.
pub(crate) type Placed = HashMap<Slot, Vec<Seg>>;

/// One table's rows in one source, as a writer edits them: the model
/// index of its first row, the appends that go in it, and its view payload.
pub(crate) struct Batch<'b, 'm, K> {
    pub source: &'b Source,
    pub table: &'b Table,
    pub first: usize,
    pub changes: &'b Changes<'m>,
    pub new: &'b [usize],
    pub kind: K,
}

impl<K> Batch<'_, '_, K> {
    pub fn at_rows<'a, T>(&self, items: &'a [T]) -> impl Iterator<Item = (usize, &'a T)> {
        (self.first..).zip(items)
    }
}

pub(crate) fn encode(
    files: &[FolderFile],
    graph: &EncodeGraph,
    mapping: &crate::mapping::Mapping,
    scope: Scope,
) -> Result<FolderPatch, CodecError> {
    let sources = sources(files, mapping)?;
    let model = Model::decode(&sources, mapping, scope)?;
    let plan = plan::plan(&sources, &model, mapping, graph)?;
    let (texts, placed) = render::render(&sources, &model, mapping, &plan.changes)?;
    let mut keys = HashMap::new();
    for node in &graph.nodes {
        keys.insert(node.id, plan.key(node.id, &placed)?);
    }
    let mut next = files.to_vec();
    let mut writes = Vec::new();
    for (source, text) in sources.iter().zip(texts) {
        if text != source.text {
            let file = &mut next[source.file];
            file.bytes = text.into_bytes();
            writes.push(file.clone());
        }
    }
    readback::readback(&next, graph, mapping, &keys, scope)?;
    let keys = graph
        .nodes
        .iter()
        .filter(|n| n.key.as_ref() != Some(&keys[&n.id]))
        .map(|n| NodeKey {
            id: n.id,
            key: keys[&n.id].clone(),
        })
        .collect();
    Ok(FolderPatch {
        writes,
        deletes: Vec::new(),
        keys,
    })
}

/// A cell bound to the row's place (`$file`, `$index(n)`, an outer
/// `$key(n)`) set to anything but where the edits leave the row.
fn unmovable(what: &str, binding: &str) -> CodecError {
    refuse(format!(
        "{what}: {binding} is the row's place, which an edit does not move"
    ))
}

/// Refuses an edit to a `$file` cell of a row in `path` unless it names `path`.
fn pin_file(edit: &CellEdit, path: &str, what: impl FnOnce() -> String) -> Result<(), CodecError> {
    match edit {
        CellEdit::Keep => Ok(()),
        CellEdit::Set {
            value: CypherValue::Str(named),
            ..
        } if named == path => Ok(()),
        CellEdit::Clear | CellEdit::Set { .. } => Err(unmovable(&what(), "$file")),
    }
}

pub(crate) fn same_props(a: &Props, b: &Props) -> bool {
    a.len() == b.len() && a.iter().all(|(k, v)| b.get(k).is_some_and(|w| same(v, w)))
}
