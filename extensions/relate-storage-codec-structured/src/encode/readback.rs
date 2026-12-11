//! The edited files decoded again: the graph they read back as must be
//! the graph encoded, every node under the key the edits give it.

use std::collections::{HashMap, HashSet};

use relate_model::folder_codec::{CodecError, CodecErrorKind, EncodeGraph, FolderFile};

use super::same_props;
use crate::decode::{Model, Props, Scope};
use crate::mapping::Mapping;
use crate::refuse;
use crate::rows::sources;

const PREFIX: &str = "the edited files do not read back as the graph";

pub(super) fn readback(
    files: &[FolderFile],
    graph: &EncodeGraph,
    mapping: &Mapping,
    keys: &HashMap<i64, String>,
    scope: Scope,
) -> Result<(), CodecError> {
    let fail = |detail: String| refuse(format!("{PREFIX}: {detail}"));
    let sources = sources(files, mapping).map_err(unreadable)?;
    let decoded = Model::decode(&sources, mapping, scope)
        .map_err(unreadable)?
        .graph(mapping);
    let by_key: HashMap<&str, _> = decoded.nodes.iter().map(|n| (n.key.as_str(), n)).collect();
    let wanted: HashSet<&str> = keys.values().map(String::as_str).collect();
    if let Some(extra) = decoded
        .nodes
        .iter()
        .find(|n| !wanted.contains(n.key.as_str()))
    {
        return Err(fail(format!("'{}' appears", extra.key)));
    }
    for node in &graph.nodes {
        let key = keys[&node.id].as_str();
        let found = by_key
            .get(key)
            .ok_or_else(|| fail(format!("'{key}' is missing")))?;
        if found.labels != node.labels || !same_props(&found.props, &node.props) {
            return Err(fail(format!(
                "'{key}' reads back with other labels or properties"
            )));
        }
    }
    let mut expected: HashMap<(&str, &str, &str), Vec<&Props>> = HashMap::new();
    for rel in &graph.rels {
        expected
            .entry((&rel.rel_type, &keys[&rel.start], &keys[&rel.end]))
            .or_default()
            .push(&rel.props);
    }
    for rel in &decoded.rels {
        let shape = (rel.rel_type.as_str(), rel.start.as_str(), rel.end.as_str());
        let left = expected.get_mut(&shape).and_then(|left| {
            let at = left.iter().position(|p| same_props(p, &rel.props))?;
            Some(left.swap_remove(at))
        });
        if left.is_none() {
            return Err(fail(format!(
                "({})-[:{}]->({}) appears",
                rel.start, rel.rel_type, rel.end
            )));
        }
    }
    match expected.iter().find(|(_, left)| !left.is_empty()) {
        Some(((rel_type, start, end), _)) => {
            Err(fail(format!("({start})-[:{rel_type}]->({end}) is missing")))
        }
        None => Ok(()),
    }
}

/// A decode refusal of the edited files as the encode's own: the graph is
/// what the files cannot hold.
fn unreadable(error: CodecError) -> CodecError {
    CodecError {
        kind: CodecErrorKind::Unsupported,
        message: format!("{PREFIX}: {}", error.message),
    }
}
