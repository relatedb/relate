//! The commit check (ADR-0837 §1): the first call needs the files a
//! delta touches, the next encodes the delta laid over them. A key in
//! them naming a node in an unread file joins nothing ([`Scope::Part`]).
//! A new node's row, and the row of a relationship mapped from a table of
//! its own, go in the file [`Table::placement`] names; with none, no file
//! the check can read decides the row, and it refuses.

use std::collections::{BTreeSet, HashMap, HashSet};

use relate_model::folder_codec::{
    CheckAnswer, CodecError, EncodeGraph, EncodeNode, EncodeRel, FolderFile, GraphDelta, NodeKey,
};

use crate::decode::{Model, Scope};
use crate::encode::encode;
use crate::mapping::{End, Host, Mapping, RelMap};
use crate::refuse;
use crate::rows::sources;
use crate::table::Table;

pub(crate) fn check(
    paths: &[String],
    files: &[FolderFile],
    delta: &GraphDelta,
    mapping: &Mapping,
) -> Result<CheckAnswer, CodecError> {
    let missing: Vec<String> = reach(delta, mapping)?
        .into_iter()
        .filter(|path| !paths.contains(path))
        .collect();
    if !missing.is_empty() {
        return Ok(CheckAnswer::Need(missing));
    }
    encode(
        files,
        &overlay(files, delta, mapping)?,
        mapping,
        Scope::Part,
    )?;
    Ok(CheckAnswer::Admit)
}

/// A node the delta carries: written (with its properties), an endpoint
/// of a written relationship (by its key), or neither.
#[derive(Clone, Copy)]
enum DeltaNode<'d> {
    Written(&'d EncodeNode),
    Endpoint(&'d NodeKey),
    Absent,
}

fn delta_node(delta: &GraphDelta, id: i64) -> DeltaNode<'_> {
    if let Some(node) = delta.nodes.iter().find(|node| node.id == id) {
        return DeltaNode::Written(node);
    }
    match delta.endpoints.iter().find(|node| node.id == id) {
        Some(endpoint) => DeltaNode::Endpoint(endpoint),
        None => DeltaNode::Absent,
    }
}

/// Every key the delta names, with its node id: written, endpoint and deleted nodes.
fn delta_keys(delta: &GraphDelta) -> impl Iterator<Item = (&str, i64)> {
    delta
        .nodes
        .iter()
        .filter_map(|node| node.key.as_deref().map(|key| (key, node.id)))
        .chain(
            delta
                .endpoints
                .iter()
                .chain(&delta.deleted)
                .map(|node| (node.key.as_str(), node.id)),
        )
}

/// The file a new row of `table` goes in, before any file is read.
fn place(table: &Table, named: Option<&str>, what: &str, noun: &str) -> Result<String, CodecError> {
    table.placement(named).map(String::from).ok_or_else(|| {
        refuse(format!(
            "{what} has no file to go in: table '{}' reads its files by a wildcard glob and the \
             {noun} names none; map a $file column to name one",
            table.id
        ))
    })
}

/// The files a delta touches.
fn reach(delta: &GraphDelta, mapping: &Mapping) -> Result<BTreeSet<String>, CodecError> {
    let mut paths: BTreeSet<String> = delta_keys(delta)
        .flat_map(|(key, _)| mapping.key_paths(key))
        .map(String::from)
        .collect();
    for node in delta.nodes.iter().filter(|node| node.key.is_none()) {
        let map = &mapping.nodes[mapping.node_map_of(&node.labels)?];
        let table = &mapping.tables[map.table];
        let what = format!("a new :{} node", map.label);
        let mut named = None;
        for prop in map.props.iter().filter(|prop| table.is_file(prop.column)) {
            let value = table
                .named_file(prop.column, node.props.get(&prop.name))
                .map_err(|e| refuse(format!("{what}: {e}")))?;
            named = named.or(value);
        }
        paths.insert(place(table, named, &what, "node")?);
    }
    for rel in &delta.rels {
        let (start, end) = (delta_node(delta, rel.start), delta_node(delta, rel.end));
        let (starts, ends) = (end_nodes(mapping, start)?, end_nodes(mapping, end)?);
        for map in &mapping.rels {
            let fits = starts
                .iter()
                .any(|from| ends.iter().any(|to| map.fits(&rel.rel_type, from, to)));
            if !fits || matches!(map.host, Host::Own { .. }) {
                continue;
            }
            let table = &mapping.tables[map.table];
            let what = format!("a :{} relationship", map.rel_type);
            let named = named_file(mapping, map, rel, [start, end])
                .map_err(|e| refuse(format!("{what}: {e}")))?;
            paths.insert(place(table, named.as_deref(), &what, "relationship")?);
        }
    }
    Ok(paths)
}

/// The nodes a relationship end may be mapped as, as encode maps it: a new
/// node by its labels, a keyed one by every node map whose table claims its
/// key file. Empty when the delta does not carry the end, which encode refuses.
fn end_nodes<'m>(mapping: &'m Mapping, node: DeltaNode) -> Result<Vec<&'m str>, CodecError> {
    let key = match node {
        DeltaNode::Written(EncodeNode { key: Some(key), .. })
        | DeltaNode::Endpoint(NodeKey { key, .. }) => key,
        DeltaNode::Written(EncodeNode { labels, .. }) => {
            let n = mapping.node_map_of(labels)?;
            return Ok(vec![mapping.nodes[n].node.as_str()]);
        }
        DeltaNode::Absent => return Ok(Vec::new()),
    };
    Ok(mapping
        .key_paths(key)
        .flat_map(|path| {
            mapping
                .nodes
                .iter()
                .filter(move |map| mapping.tables[map.table].claims(path))
        })
        .map(|map| map.node.as_str())
        .collect())
}

/// The file a relationship's row names in its table's `$file` column: the
/// relationship's own property there, else the end key value it holds.
fn named_file(
    mapping: &Mapping,
    map: &RelMap,
    rel: &EncodeRel,
    ends: [DeltaNode; 2],
) -> Result<Option<String>, String> {
    let table = &mapping.tables[map.table];
    let Some(column) = table.file_column() else {
        return Ok(None);
    };
    for prop in map.props.iter().filter(|prop| prop.column == column) {
        if let Some(path) = table.named_file(column, rel.props.get(&prop.name))? {
            return Ok(Some(path.to_string()));
        }
    }
    for (end, node) in [&map.from, &map.to].into_iter().zip(ends) {
        let Some(i) = end.columns.iter().position(|c| c.column == column) else {
            continue;
        };
        if let Some(path) = end_file(mapping, (table, column), end, i, node)? {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

/// The `i`-th key value of an end node as the path a table's `$file`
/// column holds: a written node's property, or an endpoint's key file
/// when its own table reads that value from `$file`.
fn end_file(
    mapping: &Mapping,
    (table, column): (&Table, usize),
    end: &End,
    i: usize,
    node: DeltaNode,
) -> Result<Option<String>, String> {
    for map in mapping.nodes.iter().filter(|map| map.node == end.node) {
        let Some(key) = map.key.get(i) else {
            continue;
        };
        let prop = &map.props[key.prop];
        let found = match node {
            DeltaNode::Written(written) => table
                .named_file(column, written.props.get(&prop.name))?
                .map(String::from),
            DeltaNode::Endpoint(endpoint) => {
                let own = &mapping.tables[map.table];
                own.is_file(prop.column)
                    .then(|| {
                        mapping
                            .key_paths(&endpoint.key)
                            .find(|path| own.claims(path))
                    })
                    .flatten()
                    .map(String::from)
            }
            DeltaNode::Absent => None,
        };
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
}

/// The graph `files` decode to with `delta` laid over it, unnamed nodes on fresh ids.
fn overlay(
    files: &[FolderFile],
    delta: &GraphDelta,
    mapping: &Mapping,
) -> Result<EncodeGraph, CodecError> {
    let sources = sources(files, mapping)?;
    let held = Model::decode(&sources, mapping, Scope::Part)?.graph(mapping);
    let mut ids: HashMap<String, i64> = delta_keys(delta)
        .map(|(key, id)| (key.to_string(), id))
        .collect();
    let written: HashSet<i64> = delta
        .nodes
        .iter()
        .map(|node| node.id)
        .chain(delta.deleted.iter().map(|node| node.id))
        .collect();
    let mut next = ids
        .values()
        .chain(delta.nodes.iter().map(|node| &node.id))
        .max()
        .map_or(0, |id| id + 1);
    let mut graph = EncodeGraph {
        nodes: delta.nodes.clone(),
        rels: delta.rels.clone(),
    };
    for node in held.nodes {
        let id = *ids.entry(node.key.clone()).or_insert_with(|| {
            next += 1;
            next - 1
        });
        if !written.contains(&id) {
            graph.nodes.push(EncodeNode {
                id,
                key: Some(node.key),
                labels: node.labels,
                props: node.props,
            });
        }
    }
    let mut next_rel = delta
        .rels
        .iter()
        .map(|rel| rel.id)
        .max()
        .map_or(0, |id| id + 1);
    for rel in held.rels {
        let (start, end) = (ids[&rel.start], ids[&rel.end]);
        if written.contains(&start) || written.contains(&end) {
            continue;
        }
        graph.rels.push(EncodeRel {
            id: next_rel,
            rel_type: rel.rel_type,
            start,
            end,
            props: rel.props,
        });
        next_rel += 1;
    }
    Ok(graph)
}
