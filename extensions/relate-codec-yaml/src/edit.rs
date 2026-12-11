//! Byte-range edits over one file's text: replace a value, append or
//! remove a mapping entry, append or remove a sequence item, rewrite a
//! block list. Every edit touches only the bytes of what changes. Flow
//! (inline) collections, which is every JSON object and array, take their
//! entries comma-aware and are resolved together at [`Edits::apply`], so
//! any mix of removals and appends on one collection composes. A block
//! collection's removals are resolved there too: one that loses every
//! member and gains none is written empty (`{}`, `[]`).
//!
//! A rewritten node keeps its anchor and tag in front of its new content.
//! Removing a node takes its anchors with it, so [`Edits::apply`] refuses
//! a batch that removes an anchor some alias it keeps still refers to.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;

use relate_model::folder_codec::CodecError;
use relate_model::CypherValue;

use crate::render::{inline, styled};
use crate::splice::{unsupported, Splices};
use crate::text::{break_before, column, line_end, line_indent, line_start};
use crate::yaml::{Anchor, Kind, MapEntry, Node, Origin, Scalar};
use crate::{Context, Syntax};

struct Flow {
    open: usize,
    close: usize,
    spans: Vec<(usize, usize)>,
    removed: BTreeSet<usize>,
    added: Vec<String>,
}

/// A block collection's removals: each member's bytes, or why they cannot
/// go alone.
struct Block {
    body: usize,
    end: usize,
    members: usize,
    empty: &'static str,
    what: String,
    removed: BTreeMap<usize, Result<Range<usize>, CodecError>>,
    grows: bool,
    /// A mapping's only entry, which it cannot lose while it gains others.
    only: Option<String>,
}

/// Where an edit to a collection lands: its flow record (by index), or
/// its block lines.
enum Target {
    Flow(usize),
    Block,
}

/// One item of a list [`Edits::set_list`] writes: an original item kept
/// as its own text, or a value written anew.
pub enum ListItem<'n> {
    Keep(&'n Node),
    Write(CypherValue),
}

pub struct Edits<'t> {
    splices: Splices<'t>,
    syntax: Syntax,
    flows: Vec<Flow>,
    blocks: Vec<Block>,
    /// Anchors the edits remove, and per anchor the aliases they remove.
    dropped: Vec<Anchor>,
    unlinked: HashMap<usize, usize>,
}

impl<'t> Edits<'t> {
    pub fn new(path: &'t str, text: &'t str, syntax: Syntax) -> Self {
        Self::over(Splices::new(path, text), syntax)
    }

    /// Edits over byte splices already made beside them, which must not
    /// touch what the edits do: [`Edits::apply`] refuses an overlap.
    pub fn over(splices: Splices<'t>, syntax: Syntax) -> Self {
        Self {
            splices,
            syntax,
            flows: Vec::new(),
            blocks: Vec::new(),
            dropped: Vec::new(),
            unlinked: HashMap::new(),
        }
    }

    fn text(&self) -> &'t str {
        self.splices.text
    }

    fn unsupported(&self, detail: impl std::fmt::Display) -> CodecError {
        unsupported(self.splices.path, detail)
    }

    /// The one dispatch for an edit inside a collection: an alias is
    /// refused, a flow collection gets (or reuses) its flow record.
    fn target(&mut self, collection: &Node, what: &str) -> Result<Target, CodecError> {
        if collection.aliased() {
            return Err(self.unsupported(format!("{what} is an alias; it cannot be edited")));
        }
        let spans = match collection.kind() {
            Kind::Seq { flow: true, items } => items.iter().map(|n| (n.start, n.end)).collect(),
            Kind::Map {
                flow: true,
                entries,
            } => entries.iter().map(|e| (e.key.start, e.value.end)).collect(),
            _ => return Ok(Target::Block),
        };
        if let Some(at) = self.flows.iter().position(|f| f.open == collection.body) {
            return Ok(Target::Flow(at));
        }
        self.flows.push(Flow {
            open: collection.body,
            close: collection.end,
            spans,
            removed: BTreeSet::new(),
            added: Vec::new(),
        });
        Ok(Target::Flow(self.flows.len() - 1))
    }

    /// The one rule for rewriting a node's content in place: its text is
    /// its own, and there is content to rewrite.
    fn in_place(&self, node: &Node, what: &str) -> Result<(), CodecError> {
        if node.aliased() || node.body == node.end {
            return Err(self.unsupported(format!(
                "{what} holds an alias or an empty value; it cannot be rewritten in place"
            )));
        }
        Ok(())
    }

    /// The removal record of the block collection `node`.
    fn block(
        &mut self,
        node: &Node,
        members: usize,
        empty: &'static str,
        what: &str,
    ) -> &mut Block {
        let at = match self.blocks.iter().position(|b| b.body == node.body) {
            Some(at) => at,
            None => {
                self.blocks.push(Block {
                    body: node.body,
                    end: node.end,
                    members,
                    empty,
                    what: what.to_string(),
                    removed: BTreeMap::new(),
                    grows: false,
                    only: None,
                });
                self.blocks.len() - 1
            }
        };
        &mut self.blocks[at]
    }

    /// The entries of a block mapping written in place, checked non-empty.
    fn block_map<'n>(&self, map: &'n Node, what: &str) -> Result<&'n [MapEntry], CodecError> {
        match map.entries() {
            Some(entries) if !entries.is_empty() => Ok(entries),
            _ => Err(self.unsupported(format!("{what} is not a block mapping written in place"))),
        }
    }

    fn push(&mut self, start: usize, end: usize, text: String) {
        self.splices.splice(start..end, text);
    }

    /// `text` ending in a line break exactly when the region it replaces does.
    fn fit_line_end(&self, start: usize, end: usize, mut text: String) -> String {
        let ends_line = self.text()[start..end].ends_with('\n');
        if ends_line && !text.ends_with('\n') {
            text.push('\n');
        } else if !ends_line && text.ends_with('\n') {
            text.pop();
        }
        text
    }

    /// Records the anchors and aliases removing `node` takes out.
    fn drop_node(&mut self, node: &Node) {
        match &node.origin {
            Origin::Alias { anchor, .. } => {
                *self.unlinked.entry(anchor.id).or_default() += 1;
                return;
            }
            Origin::InsideAlias(_) => return,
            Origin::Written {
                anchor: Some(anchor),
                ..
            } => self.dropped.push(anchor.clone()),
            Origin::Written { anchor: None, .. } => {}
        }
        self.drop_children(node);
    }

    fn drop_children(&mut self, node: &Node) {
        for child in node.children() {
            self.drop_node(child);
        }
    }

    /// Rewrites the scalar `node` in its original style.
    pub fn set_scalar(
        &mut self,
        node: &Node,
        what: &str,
        value: &CypherValue,
    ) -> Result<(), CodecError> {
        let Kind::Scalar(Scalar { style, .. }) = node.kind() else {
            return Err(self.unsupported(format!("{what} does not hold a scalar")));
        };
        self.in_place(node, what)?;
        let text = self.text();
        let region = &text[node.body..node.end];
        let header = region.split_once('\n').map_or(region, |(line, _)| line);
        let indent = if node.is_block_scalar() {
            region
                .split('\n')
                .skip(1)
                .find(|line| !line.trim().is_empty())
                .map(|line| line.len() - line.trim_start_matches(' ').len())
                .unwrap_or_else(|| line_indent(text, node.start) + 2)
        } else {
            0
        };
        let text = styled(value, *style, node.context, header, indent, self.syntax)?;
        let text = self.fit_line_end(node.body, node.end, text);
        self.push(node.body, node.end, text);
        Ok(())
    }

    /// Adds `entries` to `map`: a block mapping takes them after its last
    /// entry, a flow one comma-aware at its end.
    pub fn append(&mut self, map: &Node, what: &str, entries: &[String]) -> Result<(), CodecError> {
        if entries.is_empty() {
            return Ok(());
        }
        if let Target::Flow(at) = self.target(map, what)? {
            self.flows[at].added.extend_from_slice(entries);
            return Ok(());
        }
        let held = self.block_map(map, what)?;
        let source = self.text();
        let pad = " ".repeat(column(source, held[0].key.start));
        let end = line_end(source, held[held.len() - 1].value.end);
        let text: String = entries
            .iter()
            .map(|entry| format!("{pad}{entry}\n"))
            .collect();
        self.push(end, end, format!("{}{text}", break_before(source, end)));
        self.block(map, held.len(), "{}", what).grows = true;
        Ok(())
    }

    /// Replaces `node`'s content with `text` verbatim, after its anchor and tag.
    pub fn replace(&mut self, node: &Node, what: &str, text: String) -> Result<(), CodecError> {
        self.in_place(node, what)?;
        let text = self.fit_line_end(node.body, node.end, text);
        self.push(node.body, node.end, text);
        self.drop_children(node);
        Ok(())
    }

    pub fn remove(&mut self, map: &Node, what: &str, key: &str) -> Result<(), CodecError> {
        let Some(entries) = map.entries() else {
            return Err(self.unsupported(format!("{what} is not a mapping")));
        };
        let Some(i) = entries.iter().position(|e| e.key.scalar() == Some(key)) else {
            return Err(self.unsupported(format!("{what} holds no '{key}'")));
        };
        let MapEntry { key: k, value: v } = &entries[i];
        let text = self.text();
        if let Target::Flow(at) = self.target(map, what)? {
            self.flows[at].removed.insert(i);
        } else {
            let entries = self.block_map(map, what)?;
            let start = line_start(text, k.start);
            let bytes = if text[start..k.start].trim().is_empty() {
                Ok(start..line_end(text, v.end))
            } else {
                match entries.get(i + 1) {
                    Some(MapEntry { key: next, .. }) => Ok(k.start..next.start),
                    None => {
                        Err(self.unsupported(format!("{what}: '{key}' cannot be removed in place")))
                    }
                }
            };
            let block = self.block(map, entries.len(), "{}", what);
            block.removed.insert(i, bytes);
            if entries.len() < 2 {
                block.only = Some(key.to_string());
            }
        }
        self.drop_node(k);
        self.drop_node(v);
        Ok(())
    }

    pub fn remove_item(&mut self, seq: &Node, what: &str, index: usize) -> Result<(), CodecError> {
        let Some(mut items) = seq.items() else {
            return Err(self.unsupported(format!("{what} is not a sequence")));
        };
        let members = items.len();
        let Some(item) = items.nth(index) else {
            return Err(self.unsupported(format!("{what} holds no item {index}")));
        };
        if let Target::Flow(at) = self.target(seq, what)? {
            self.flows[at].removed.insert(index);
        } else {
            let text = self.text();
            let before = text[..item.start].trim_end_matches(' ');
            let start = line_start(text, before.len());
            let alone = before
                .strip_suffix('-')
                .is_some_and(|p| p[start..].trim().is_empty());
            let bytes = if alone {
                Ok(start..line_end(text, item.end))
            } else {
                Err(self.unsupported(format!("{what}: item {index} cannot be removed in place")))
            };
            self.block(seq, members, "[]", what)
                .removed
                .insert(index, bytes);
        }
        self.drop_node(item);
        Ok(())
    }

    pub fn push_item(&mut self, seq: &Node, what: &str, item: &str) -> Result<(), CodecError> {
        let Some(items) = seq.items() else {
            return Err(self.unsupported(format!("{what} is not a sequence")));
        };
        if let Target::Flow(at) = self.target(seq, what)? {
            self.flows[at].added.push(item.to_string());
            return Ok(());
        }
        let members = items.len();
        let text = self.text();
        let dash = items.last().and_then(|last| {
            let dash = text[..last.start].trim_end_matches(' ').strip_suffix('-')?;
            Some((dash.len(), last.end))
        });
        let Some((dash, last_end)) = dash else {
            return Err(self.unsupported(format!("{what}: an item cannot be appended in place")));
        };
        let end = line_end(text, last_end);
        let pad = " ".repeat(column(text, dash));
        let text = format!("{}{pad}- {item}\n", break_before(text, end));
        self.push(end, end, text);
        self.block(seq, members, "[]", what).grows = true;
        Ok(())
    }

    /// Rewrites the block sequence under `key` as `items`, which hold at
    /// least one item: an empty list has no block form.
    pub fn set_list(
        &mut self,
        map: &Node,
        what: &str,
        key: &str,
        items: &[ListItem],
    ) -> Result<(), CodecError> {
        if items.is_empty() {
            return Err(self.unsupported(format!(
                "{what}: '{key}' cannot be rewritten as an empty block list"
            )));
        }
        let Some(node) = map.get(key) else {
            return Err(self.unsupported(format!("{what} holds no '{key}'")));
        };
        let Kind::Seq {
            flow: false,
            items: old,
        } = node.kind()
        else {
            return Err(self.unsupported(format!("{what}: '{key}' is not a block sequence")));
        };
        self.in_place(node, what)?;
        let source = self.text();
        let pad = " ".repeat(column(source, node.body));
        let start = line_start(source, node.body);
        let end = line_end(source, node.end);
        let mut text = String::new();
        let mut kept = BTreeSet::new();
        for item in items {
            let item = match item {
                ListItem::Keep(original) => {
                    kept.insert(original.start);
                    source[original.start..original.end].to_string()
                }
                ListItem::Write(value) => inline(value, Context::Block, self.syntax)?,
            };
            text.push_str(&format!("{pad}- {item}\n"));
        }
        let text = self.fit_line_end(start, end, text);
        self.push(start, end, text);
        for item in old.iter().filter(|item| !kept.contains(&item.start)) {
            self.drop_node(item);
        }
        Ok(())
    }

    /// Applies every edit through [`Splices::apply`], refusing a batch
    /// that removes an anchor an alias it keeps refers to.
    pub fn apply(mut self) -> Result<String, CodecError> {
        for flow in std::mem::take(&mut self.flows) {
            self.resolve(flow);
        }
        for block in std::mem::take(&mut self.blocks) {
            self.settle(block)?;
        }
        let path = self.splices.path;
        let out = self.splices.apply()?;
        for anchor in &self.dropped {
            let unlinked = self.unlinked.get(&anchor.id).copied().unwrap_or(0);
            let left = anchor.refs().saturating_sub(unlinked);
            if left > 0 {
                let name = &anchor.name;
                return Err(unsupported(
                    path,
                    format!(
                        "the anchor '&{name}' cannot be removed: {left} alias(es) '*{name}' still refer to it"
                    ),
                ));
            }
        }
        Ok(out)
    }

    /// A block collection's removals as splices: the whole collection
    /// written empty when it loses every member and gains none.
    fn settle(&mut self, block: Block) -> Result<(), CodecError> {
        let Block {
            body,
            end,
            members,
            empty,
            what,
            removed,
            grows,
            only,
        } = block;
        if !removed.is_empty() && removed.len() == members && !grows {
            let text = self.fit_line_end(body, end, empty.to_string());
            self.push(body, end, text);
            return Ok(());
        }
        if let Some(key) = only {
            return Err(self.unsupported(format!("{what} cannot lose its only entry '{key}'")));
        }
        for bytes in removed.into_values() {
            let bytes = bytes?;
            self.push(bytes.start, bytes.end, String::new());
        }
        Ok(())
    }

    fn resolve(&mut self, flow: Flow) {
        let Flow {
            open,
            close,
            spans,
            removed,
            added,
        } = flow;
        let Some(&(first, _)) = spans.first() else {
            self.push(open + 1, close - 1, added.join(", "));
            return;
        };
        let text = self.text();
        let sep = if text[open..first].contains('\n') {
            format!(",\n{}", " ".repeat(column(text, first)))
        } else {
            ", ".to_string()
        };
        let last_end = spans[spans.len() - 1].1;
        let Some(kept) = (0..spans.len()).rev().find(|i| !removed.contains(i)) else {
            if added.is_empty() {
                self.push(open + 1, close - 1, String::new());
            } else {
                self.push(first, last_end, added.join(&sep));
            }
            return;
        };
        for &i in &removed {
            if i < kept {
                self.push(spans[i].0, spans[i + 1].0, String::new());
            } else {
                self.push(spans[i - 1].1, spans[i].1, String::new());
            }
        }
        let text: String = added.iter().map(|entry| format!("{sep}{entry}")).collect();
        if !text.is_empty() {
            self.push(last_end, last_end, text);
        }
    }
}
