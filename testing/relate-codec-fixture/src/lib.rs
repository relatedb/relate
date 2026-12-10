//! The `lines` folder codec (ADR-0834), a test fixture: plain-text files
//! as a keyed graph.
//!
//! It selects every visible `*.txt` file (never a hidden one, which no
//! encode could write back). Every such file decodes into a
//! `:File {path}` node keyed by its path, and every non-blank line into a
//! `:Line {text}` node keyed `<path>#<line number>`, joined by
//! `HAS_LINE {order: <line number>}`. Blank lines carry no node.
//!
//! Encode writes line `order` at line number `order`, filling the gaps
//! with blank lines, so a decode of the written file gives back the graph
//! it was encoded from: an edited text, a created line, a deleted line (a
//! blank line in its place), a created, renamed (`SET f.path`) or deleted
//! file. A file whose lines are unchanged is never written. Every other
//! state — another label, relationship type or property, a line without
//! exactly one file, two lines at one order, a text that is blank or spans
//! lines — is refused as unsupported.

use std::collections::BTreeMap;

use indexmap::IndexMap;
use relate_model::folder_codec::{
    CodecError, CodecGraph, CodecNode, CodecOntology, CodecRel, EncodeGraph, EncodeNode,
    FolderFile, FolderPatch, NodeKey,
};
use relate_model::CypherValue;
use relate_wire::codec::{CodecHandler, CodecInfo};

/// The package's name and version: `package/extension.json`'s, which a
/// test pins them to.
const NAME: &str = "lines-codec";
const VERSION: &str = "0.1.0";

const EXTENSION: &str = "txt";
const FILE: &str = "File";
const LINE: &str = "Line";
const HAS_LINE: &str = "HAS_LINE";
const PATH: &str = "path";
const TEXT: &str = "text";
const ORDER: &str = "order";

/// The `lines` codec: the crate's one public surface, served by the
/// child's `main`.
pub struct LinesCodec;

impl LinesCodec {
    /// The identity `initialize` answers.
    pub fn info() -> CodecInfo {
        CodecInfo {
            name: NAME.to_string(),
            version: VERSION.to_string(),
            file_extensions: vec![EXTENSION.to_string()],
            wants_ontology: false,
        }
    }
}

impl CodecHandler for LinesCodec {
    fn select(
        &mut self,
        _info: &CodecInfo,
        paths: &[String],
        _ontology: Option<&CodecOntology>,
    ) -> Result<Vec<String>, CodecError> {
        Ok(paths
            .iter()
            .filter(|path| selectable(path))
            .cloned()
            .collect())
    }

    fn decode(
        &mut self,
        files: &[FolderFile],
        _ontology: Option<&CodecOntology>,
    ) -> Result<CodecGraph, CodecError> {
        decode(files)
    }

    fn encode(
        &mut self,
        files: &[FolderFile],
        graph: &EncodeGraph,
        _ontology: Option<&CodecOntology>,
    ) -> Result<FolderPatch, CodecError> {
        encode(files, graph)
    }
}

/// One file's lines: line number to text, blank lines absent.
type Lines = BTreeMap<i64, String>;

fn line_key(path: &str, order: i64) -> String {
    format!("{path}#{order}")
}

fn read_lines(file: &FolderFile) -> Result<Lines, CodecError> {
    let text = std::str::from_utf8(&file.bytes)
        .map_err(|_| CodecError::malformed(format!("{}: not UTF-8 text", file.path)))?;
    Ok((1..)
        .zip(text.lines())
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(order, line)| (order, line.to_string()))
        .collect())
}

fn render(lines: &Lines) -> Vec<u8> {
    let last = lines.keys().next_back().copied().unwrap_or(0);
    let mut out = String::new();
    for order in 1..=last {
        if let Some(text) = lines.get(&order) {
            out.push_str(text);
        }
        out.push('\n');
    }
    out.into_bytes()
}

fn decode(files: &[FolderFile]) -> Result<CodecGraph, CodecError> {
    let mut graph = CodecGraph::default();
    for file in files {
        graph.nodes.push(CodecNode {
            key: file.path.clone(),
            labels: vec![FILE.to_string()],
            props: IndexMap::from([(PATH.to_string(), CypherValue::Str(file.path.clone()))]),
        });
        for (order, text) in read_lines(file)? {
            let key = line_key(&file.path, order);
            graph.nodes.push(CodecNode {
                key: key.clone(),
                labels: vec![LINE.to_string()],
                props: IndexMap::from([(TEXT.to_string(), CypherValue::Str(text))]),
            });
            graph.rels.push(CodecRel {
                rel_type: HAS_LINE.to_string(),
                start: file.path.clone(),
                end: key,
                props: IndexMap::from([(ORDER.to_string(), CypherValue::Int(order))]),
            });
        }
    }
    Ok(graph)
}

/// The node's one string property `name`, refusing any other property.
fn only_string<'a>(node: &'a EncodeNode, label: &str, name: &str) -> Result<&'a str, CodecError> {
    if let Some(other) = node.props.keys().find(|key| *key != name) {
        return Err(CodecError::unsupported(format!(
            "a :{label} carries only '{name}', not '{other}'"
        )));
    }
    match node.props.get(name) {
        Some(CypherValue::Str(value)) => Ok(value),
        _ => Err(CodecError::unsupported(format!(
            "a :{label} needs a string '{name}' property"
        ))),
    }
}

/// Whether `path` is one the codec reads: a relative, non-hidden
/// `*.txt` path.
fn selectable(path: &str) -> bool {
    path.ends_with(&format!(".{EXTENSION}"))
        && !path.contains('\\')
        && path
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.'))
}

/// [`selectable`] as an encode refusal naming the path.
fn check_path(path: &str) -> Result<(), CodecError> {
    if selectable(path) {
        Ok(())
    } else {
        Err(CodecError::unsupported(format!(
            "'{path}' is not a relative, non-hidden *.{EXTENSION} path"
        )))
    }
}

fn check_text(text: &str) -> Result<(), CodecError> {
    if text.trim().is_empty() || text.contains(['\n', '\r']) {
        Err(CodecError::unsupported(format!(
            "{text:?} is not one non-blank line"
        )))
    } else {
        Ok(())
    }
}

fn encode(files: &[FolderFile], graph: &EncodeGraph) -> Result<FolderPatch, CodecError> {
    let nodes = classify_nodes(graph)?;
    let placement = place_lines(&nodes, graph)?;
    let mut patch = file_patch(files, &placement.files)?;
    patch.keys = node_keys(&nodes, &placement.slots);
    Ok(patch)
}

/// What one node is, decided once by [`classify_nodes`]: a file with its
/// path, or a line with its text.
#[derive(Clone, Copy)]
enum NodeKind<'g> {
    File(&'g str),
    Line(&'g str),
}

/// One classified node: the node and what it is.
struct Classified<'g> {
    node: &'g EncodeNode,
    kind: NodeKind<'g>,
}

/// Sort every node into a file or a line (by node id), refusing any other
/// node.
fn classify_nodes(graph: &EncodeGraph) -> Result<BTreeMap<i64, Classified<'_>>, CodecError> {
    let mut nodes = BTreeMap::new();
    for node in &graph.nodes {
        let kind = match node.labels.as_slice() {
            [label] if label == FILE => {
                let path = only_string(node, FILE, PATH)?;
                check_path(path)?;
                NodeKind::File(path)
            }
            [label] if label == LINE => {
                let text = only_string(node, LINE, TEXT)?;
                check_text(text)?;
                NodeKind::Line(text)
            }
            labels => {
                return Err(CodecError::unsupported(format!(
                    "a node must be exactly :{FILE} or :{LINE}, not {labels:?}"
                )))
            }
        };
        nodes.insert(node.id, Classified { node, kind });
    }
    Ok(nodes)
}

/// Where one line sits: its file's path and its order there.
struct LineSlot<'g> {
    path: &'g str,
    order: i64,
}

/// Where every line sits (by line node id), and each file's new lines (by
/// path) — a file with none is an empty file.
struct Placement<'g> {
    slots: BTreeMap<i64, LineSlot<'g>>,
    files: BTreeMap<&'g str, Lines>,
}

/// Seed every file (refusing two files at one path) and place every line
/// through its one `HAS_LINE`, refusing any other relationship, a line in
/// two files or at a taken order, and a line in no file — so every line
/// node has its slot.
fn place_lines<'g>(
    nodes: &BTreeMap<i64, Classified<'g>>,
    graph: &EncodeGraph,
) -> Result<Placement<'g>, CodecError> {
    let mut placement = Placement {
        slots: BTreeMap::new(),
        files: BTreeMap::new(),
    };
    for classified in nodes.values() {
        if let NodeKind::File(path) = classified.kind {
            if placement.files.insert(path, Lines::new()).is_some() {
                return Err(CodecError::unsupported(format!(
                    "two :{FILE} nodes share path '{path}'"
                )));
            }
        }
    }
    for rel in &graph.rels {
        if rel.rel_type != HAS_LINE {
            return Err(CodecError::unsupported(format!(
                "only :{HAS_LINE} relationships, not :{}",
                rel.rel_type
            )));
        }
        let kind = |id| nodes.get(&id).map(|classified| classified.kind);
        let (Some(NodeKind::File(path)), Some(NodeKind::Line(text))) =
            (kind(rel.start), kind(rel.end))
        else {
            return Err(CodecError::unsupported(format!(
                "a :{HAS_LINE} runs from a :{FILE} to a :{LINE}"
            )));
        };
        let order = match (rel.props.len(), rel.props.get(ORDER)) {
            (1, Some(CypherValue::Int(order))) if *order >= 1 => *order,
            _ => {
                return Err(CodecError::unsupported(format!(
                    "a {HAS_LINE} carries exactly one positive integer '{ORDER}'"
                )))
            }
        };
        if placement
            .slots
            .insert(rel.end, LineSlot { path, order })
            .is_some()
        {
            return Err(CodecError::unsupported(format!(
                "a :{LINE} belongs to two files"
            )));
        }
        if placement
            .files
            .get_mut(path)
            .expect("every :File node's path has its line map")
            .insert(order, text.to_string())
            .is_some()
        {
            return Err(CodecError::unsupported(format!(
                "{path}: two lines at order {order}"
            )));
        }
    }
    if let Some(orphan) = nodes.iter().find_map(|(id, classified)| {
        (matches!(classified.kind, NodeKind::Line(_)) && !placement.slots.contains_key(id))
            .then_some(id)
    }) {
        return Err(CodecError::unsupported(format!(
            "the :{LINE} {orphan} has no file"
        )));
    }
    Ok(placement)
}

/// The writes and deletes that turn `files` into `new_files`: a file whose
/// lines are unchanged is never written.
fn file_patch(
    files: &[FolderFile],
    new_files: &BTreeMap<&str, Lines>,
) -> Result<FolderPatch, CodecError> {
    let mut patch = FolderPatch::default();
    let originals: BTreeMap<&str, &FolderFile> = files
        .iter()
        .map(|file| (file.path.as_str(), file))
        .collect();
    for (path, lines) in new_files {
        let unchanged = match originals.get(path) {
            Some(original) => read_lines(original)? == *lines,
            None => false,
        };
        if !unchanged {
            patch.writes.push(FolderFile {
                path: path.to_string(),
                bytes: render(lines),
            });
        }
    }
    patch.deletes = originals
        .keys()
        .filter(|path| !new_files.contains_key(*path))
        .map(|path| path.to_string())
        .collect();
    Ok(patch)
}

/// The key of every node that has none or whose key changed: a file's is
/// its path, a line's its file's path and its order.
fn node_keys(
    nodes: &BTreeMap<i64, Classified<'_>>,
    slots: &BTreeMap<i64, LineSlot<'_>>,
) -> Vec<NodeKey> {
    nodes
        .iter()
        .filter_map(|(id, classified)| {
            let key = match classified.kind {
                NodeKind::File(path) => path.to_string(),
                NodeKind::Line(_) => {
                    let slot = slots
                        .get(id)
                        .expect("every line is placed: place_lines refuses a line in no file");
                    line_key(slot.path, slot.order)
                }
            };
            (classified.node.key.as_deref() != Some(key.as_str()))
                .then_some(NodeKey { id: *id, key })
        })
        .collect()
}

#[cfg(test)]
mod tests;
