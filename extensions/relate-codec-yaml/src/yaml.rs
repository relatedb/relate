//! A YAML document as a tree whose every node knows its byte range in the
//! source text, built from `saphyr_parser` events and their span markers.
//! A scalar's range is its source token (quotes and block headers
//! included, a block scalar's trailing blank lines excluded); a block
//! collection's range runs from its first token to the end of its last
//! descendant. A node's range starts at its properties (anchor, tag);
//! its content starts at `body`. An alias's range is its own `*name` token.
//!
//! An anchored node is stored once. An alias shares it: its content is a
//! view of the anchored node built the first time it is read, one level at
//! a time, so a document whose aliases nest (the "billion laughs") costs
//! only what a reader visits. What a reader can visit is bounded too: the
//! document's expanded size — every alias counted as the nodes it stands
//! for — is checked against a budget at parse, and a document over it is
//! refused.

use std::cell::{Cell, OnceCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use relate_markdown::yaml_scalar::{resolve_plain, Context, Forms, Plain};
use relate_model::folder_codec::CodecError;
use relate_model::CypherValue;
use saphyr_parser::{Event, Parser, ScalarStyle};

use crate::text::{block_indicators, line_end};

const MAX_DEPTH: usize = 256;
/// The least expanded-node budget a document gets; a larger document gets
/// ten nodes per byte of text.
const MIN_NODE_BUDGET: usize = 1_000_000;

/// A mapping entry: its key node and its value node.
#[derive(Debug)]
pub struct MapEntry {
    pub(crate) key: Rc<Node>,
    pub(crate) value: Rc<Node>,
}

impl MapEntry {
    pub fn key(&self) -> &Node {
        &self.key
    }

    pub fn value(&self) -> &Node {
        &self.value
    }
}

#[derive(Debug)]
pub(crate) enum Kind {
    Scalar(Scalar),
    Seq { flow: bool, items: Vec<Rc<Node>> },
    Map { flow: bool, entries: Vec<MapEntry> },
}

/// A scalar's text, the style its token was written in, and the value the
/// core schema resolves it to (a quoted or tagged scalar is a string).
#[derive(Debug, Clone)]
pub(crate) struct Scalar {
    text: Rc<str>,
    pub(crate) style: ScalarStyle,
    resolved: Plain,
}

impl Scalar {
    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    pub(crate) fn typed(&self) -> CypherValue {
        match self.resolved {
            Plain::Null => CypherValue::Null,
            Plain::Bool(b) => CypherValue::Bool(b),
            Plain::Int(i) => CypherValue::Int(i),
            Plain::Float(f) => CypherValue::Float(f),
            Plain::Str => CypherValue::Str(self.text.to_string()),
        }
    }
}

#[derive(Debug)]
pub struct Node {
    pub start: usize,
    pub end: usize,
    /// Where the content starts, after the node's anchor and tag.
    pub(crate) body: usize,
    /// Whether the node is written inside a flow collection, where a plain
    /// scalar cannot hold a flow indicator.
    pub(crate) context: Context,
    pub(crate) origin: Origin,
}

/// Where a node's text and content come from, and so what editing it means.
#[derive(Debug)]
pub(crate) enum Origin {
    /// Written here, defining the anchor when it has one.
    Written { anchor: Option<Anchor>, kind: Kind },
    /// An alias token standing for the anchored node.
    Alias { anchor: Anchor, view: View },
    /// Part of what an alias stands for: its text is the anchored node's.
    InsideAlias(View),
}

/// The content of an alias, or of a node inside one: the written original,
/// seen through the alias, built on first read.
#[derive(Debug)]
pub(crate) struct View {
    of: Rc<Node>,
    kind: OnceCell<Kind>,
}

impl View {
    fn of(node: &Rc<Node>) -> View {
        View {
            of: node.original(),
            kind: OnceCell::new(),
        }
    }

    fn kind(&self) -> &Kind {
        self.kind.get_or_init(|| self.of.kind().view())
    }
}

/// The anchor a node defines, and how many aliases in the document refer
/// to it.
#[derive(Debug, Clone)]
pub(crate) struct Anchor {
    pub(crate) id: usize,
    pub(crate) name: Rc<str>,
    refs: Rc<Cell<usize>>,
}

impl Anchor {
    pub(crate) fn refs(&self) -> usize {
        self.refs.get()
    }
}

impl Kind {
    /// This content as seen through an alias: every child a view.
    fn view(&self) -> Kind {
        let inside = |node: &Rc<Node>| Rc::new(Node::inside(node));
        match self {
            Kind::Scalar(scalar) => Kind::Scalar(scalar.clone()),
            Kind::Seq { flow, items } => Kind::Seq {
                flow: *flow,
                items: items.iter().map(inside).collect(),
            },
            Kind::Map { flow, entries } => Kind::Map {
                flow: *flow,
                entries: entries
                    .iter()
                    .map(|entry| MapEntry {
                        key: inside(&entry.key),
                        value: inside(&entry.value),
                    })
                    .collect(),
            },
        }
    }
}

impl Node {
    fn inside(node: &Rc<Node>) -> Node {
        Node {
            start: node.start,
            end: node.end,
            body: node.body,
            context: node.context,
            origin: Origin::InsideAlias(View::of(node)),
        }
    }

    /// The written node this one's content is: itself, or what it views.
    fn original(self: &Rc<Self>) -> Rc<Node> {
        match &self.origin {
            Origin::Written { .. } => Rc::clone(self),
            Origin::Alias { view, .. } | Origin::InsideAlias(view) => Rc::clone(&view.of),
        }
    }

    pub(crate) fn kind(&self) -> &Kind {
        match &self.origin {
            Origin::Written { kind, .. } => kind,
            Origin::Alias { view, .. } | Origin::InsideAlias(view) => view.kind(),
        }
    }

    pub fn scalar(&self) -> Option<&str> {
        match self.kind() {
            Kind::Scalar(scalar) => Some(scalar.text()),
            _ => None,
        }
    }

    /// The value a scalar holds under the core schema; `None` for a
    /// collection.
    pub fn typed(&self) -> Option<CypherValue> {
        match self.kind() {
            Kind::Scalar(scalar) => Some(scalar.typed()),
            _ => None,
        }
    }

    pub fn entries(&self) -> Option<&[MapEntry]> {
        match self.kind() {
            Kind::Map { entries, .. } => Some(entries),
            _ => None,
        }
    }

    pub fn items(&self) -> Option<impl DoubleEndedIterator<Item = &Node> + ExactSizeIterator> {
        match self.kind() {
            Kind::Seq { items, .. } => Some(items.iter().map(|item| &**item)),
            _ => None,
        }
    }

    pub fn item(&self, index: usize) -> Option<&Node> {
        self.items()?.nth(index)
    }

    pub fn entry(&self, key: &str) -> Option<&MapEntry> {
        self.entries()?
            .iter()
            .find(|entry| entry.key.scalar() == Some(key))
    }

    pub fn get(&self, key: &str) -> Option<&Node> {
        self.entry(key).map(MapEntry::value)
    }

    /// Every child: a sequence's items, a mapping's keys and values.
    pub fn children(&self) -> impl Iterator<Item = &Node> {
        let (items, entries): (&[Rc<Node>], &[MapEntry]) = match self.kind() {
            Kind::Scalar(_) => (&[], &[]),
            Kind::Seq { items, .. } => (items, &[]),
            Kind::Map { entries, .. } => (&[], entries),
        };
        items
            .iter()
            .map(|item| &**item)
            .chain(entries.iter().flat_map(|e| [e.key(), e.value()]))
    }

    /// Whether this node is an alias or part of what one stands for: its
    /// text is not its own to edit.
    pub fn aliased(&self) -> bool {
        !matches!(self.origin, Origin::Written { .. })
    }

    pub(crate) fn is_block_scalar(&self) -> bool {
        matches!(
            self.kind(),
            Kind::Scalar(Scalar {
                style: ScalarStyle::Literal | ScalarStyle::Folded,
                ..
            })
        )
    }

    pub fn is_flow(&self) -> bool {
        match self.kind() {
            Kind::Seq { flow, .. } | Kind::Map { flow, .. } => *flow,
            Kind::Scalar(_) => false,
        }
    }

    /// Where a scalar written inside this collection sits.
    pub fn content_context(&self) -> Context {
        if self.is_flow() {
            Context::Flow
        } else {
            Context::Block
        }
    }
}

/// An open collection: where it starts, what it defines, its expanded
/// size so far, and what it has collected.
struct Frame {
    flow: bool,
    context: Context,
    start: usize,
    body: usize,
    anchor: Option<Anchor>,
    size: usize,
    content: Content,
}

enum Content {
    Seq(Vec<Rc<Node>>),
    Map {
        entries: Vec<MapEntry>,
        key: Option<Rc<Node>>,
        seen: HashSet<Rc<str>>,
    },
}

/// An anchored node, and its expanded size, for the aliases after it.
struct Defined {
    anchor: Anchor,
    node: Rc<Node>,
    size: usize,
}

pub fn parse(path: &str, text: &str) -> Result<Node, CodecError> {
    let bytes = char_byte_offsets(text);
    let byte = |index: usize| bytes.as_ref().map_or(index, |table| table[index]);
    let mut builder = Builder {
        path,
        text,
        budget: MIN_NODE_BUDGET.max(text.len().saturating_mul(10)),
        stack: Vec::new(),
        anchors: HashMap::new(),
        root: None,
        documents: 0,
    };
    for event in Parser::new_from_str(text) {
        let (event, span) = event.map_err(|e| {
            builder.malformed(format!(
                "invalid YAML at line {}: {}",
                e.marker().line(),
                e.info()
            ))
        })?;
        builder.event(event, byte(span.start.index()), byte(span.end.index()))?;
    }
    builder.finish()
}

/// The tree under construction: the open collections, the anchors defined
/// so far, and the root once it closes.
struct Builder<'t> {
    path: &'t str,
    text: &'t str,
    budget: usize,
    stack: Vec<Frame>,
    anchors: HashMap<usize, Defined>,
    root: Option<Rc<Node>>,
    documents: usize,
}

impl Builder<'_> {
    fn malformed(&self, detail: impl std::fmt::Display) -> CodecError {
        malformed(self.path, detail)
    }

    fn context(&self) -> Context {
        match self.stack.last() {
            Some(frame) if frame.flow => Context::Flow,
            _ => Context::Block,
        }
    }

    fn event(&mut self, event: Event, start: usize, end: usize) -> Result<(), CodecError> {
        let (node, size) = match event {
            Event::DocumentStart(_) => {
                self.documents += 1;
                if self.documents > 1 {
                    return Err(self.malformed("holds more than one YAML document"));
                }
                return Ok(());
            }
            Event::Scalar(value, style, anchor, tag) => (
                self.scalar(&value, style, anchor, tag.is_some(), start, end)?,
                1,
            ),
            Event::Alias(id) => self.alias(id, start, end)?,
            Event::SequenceStart(anchor, tag) => {
                return self.open(start, end, anchor, tag.is_some(), Content::Seq(Vec::new()));
            }
            Event::MappingStart(anchor, tag) => {
                let content = Content::Map {
                    entries: Vec::new(),
                    key: None,
                    seen: HashSet::new(),
                };
                return self.open(start, end, anchor, tag.is_some(), content);
            }
            Event::SequenceEnd | Event::MappingEnd => self.close(end),
            Event::StreamStart | Event::StreamEnd | Event::DocumentEnd | Event::Nothing => {
                return Ok(())
            }
        };
        self.attach(node, size)
    }

    fn scalar(
        &mut self,
        value: &str,
        style: ScalarStyle,
        anchor: usize,
        tagged: bool,
        start: usize,
        end: usize,
    ) -> Result<Rc<Node>, CodecError> {
        let text = self.text;
        let (body, name) = properties(text, start, end, anchor != 0, tagged);
        let (end, resolved) = match style {
            ScalarStyle::Literal | ScalarStyle::Folded => (block_end(text, body, end), Plain::Str),
            ScalarStyle::SingleQuoted | ScalarStyle::DoubleQuoted => {
                (quoted_end(text, body, end), Plain::Str)
            }
            ScalarStyle::Plain if tagged => (end, Plain::Str),
            ScalarStyle::Plain => (
                end,
                resolve_plain(value, Forms::Extended).map_err(|e| self.malformed(e))?,
            ),
        };
        let node = Rc::new(Node {
            start,
            end,
            body,
            context: self.context(),
            origin: Origin::Written {
                anchor: defined(anchor, name).map_err(|e| self.malformed(e))?,
                kind: Kind::Scalar(Scalar {
                    text: value.into(),
                    style,
                    resolved,
                }),
            },
        });
        self.remember(&node, 1);
        Ok(node)
    }

    fn alias(&self, id: usize, start: usize, end: usize) -> Result<(Rc<Node>, usize), CodecError> {
        let defined = self
            .anchors
            .get(&id)
            .ok_or_else(|| self.malformed(format!("alias to an unknown anchor ({id})")))?;
        let anchor = defined.anchor.clone();
        anchor.refs.set(anchor.refs.get() + 1);
        let node = Node {
            start,
            end,
            body: start,
            context: self.context(),
            origin: Origin::Alias {
                anchor,
                view: View::of(&defined.node),
            },
        };
        Ok((Rc::new(node), defined.size))
    }

    fn open(
        &mut self,
        start: usize,
        token_end: usize,
        anchor: usize,
        tagged: bool,
        content: Content,
    ) -> Result<(), CodecError> {
        if self.stack.len() >= MAX_DEPTH {
            return Err(self.malformed(format!("nests deeper than {MAX_DEPTH} levels")));
        }
        let (body, name) = properties(self.text, start, self.text.len(), anchor != 0, tagged);
        let frame = Frame {
            // A flow collection's start token is its opening bracket; a
            // block collection's covers its properties at most.
            flow: token_end > body,
            context: self.context(),
            start,
            body,
            anchor: defined(anchor, name).map_err(|e| self.malformed(e))?,
            size: 1,
            content,
        };
        self.stack.push(frame);
        Ok(())
    }

    fn close(&mut self, end_token: usize) -> (Rc<Node>, usize) {
        let Frame {
            flow,
            context,
            start,
            body,
            anchor,
            size,
            content,
        } = self
            .stack
            .pop()
            .expect("the parser balances collection events");
        let (kind, last) = match content {
            Content::Seq(items) => {
                let last = items.last().map(|n| n.end);
                let deepest = items.iter().map(|n| n.end).max();
                (Kind::Seq { flow, items }, (last, deepest))
            }
            Content::Map { entries, .. } => {
                let last = entries.last().map(|e| e.key.end.max(e.value.end));
                let deepest = entries.iter().map(|e| e.value.end).max();
                (Kind::Map { flow, entries }, (last, deepest))
            }
        };
        let end = match (flow, last) {
            (true, (last, _)) => flow_end(self.text, last.unwrap_or(body + 1), end_token),
            (false, (_, deepest)) => deepest.unwrap_or(start),
        };
        let node = Rc::new(Node {
            start,
            end,
            body,
            context,
            origin: Origin::Written { anchor, kind },
        });
        self.remember(&node, size);
        (node, size)
    }

    fn remember(&mut self, node: &Rc<Node>, size: usize) {
        if let Origin::Written {
            anchor: Some(anchor),
            ..
        } = &node.origin
        {
            let defined = Defined {
                anchor: anchor.clone(),
                node: Rc::clone(node),
                size,
            };
            self.anchors.insert(anchor.id, defined);
        }
    }

    /// Adds a finished node to the open collection, or makes it the root.
    fn attach(&mut self, node: Rc<Node>, size: usize) -> Result<(), CodecError> {
        let (path, budget) = (self.path, self.budget);
        let Some(frame) = self.stack.last_mut() else {
            self.root = Some(node);
            return Ok(());
        };
        frame.size = frame.size.saturating_add(size);
        if frame.size > budget {
            return Err(malformed(
                path,
                format!("expands to more than {budget} nodes through its aliases"),
            ));
        }
        match &mut frame.content {
            Content::Seq(items) => items.push(node),
            Content::Map { entries, key, seen } => match key.take() {
                Some(key) => entries.push(MapEntry { key, value: node }),
                None => {
                    if let Some(name) = node.scalar() {
                        if !seen.insert(name.into()) {
                            let detail = format!("key '{name}' appears more than once");
                            return Err(malformed(path, detail));
                        }
                    }
                    *key = Some(node);
                }
            },
        }
        Ok(())
    }

    fn finish(self) -> Result<Node, CodecError> {
        let Builder {
            path,
            root,
            anchors,
            ..
        } = self;
        // Aliases share anchored nodes, never the root: an alias inside the
        // root refers to an anchor closed before it, and nothing follows it.
        drop(anchors);
        let root = root.ok_or_else(|| malformed(path, "is empty"))?;
        Ok(Rc::try_unwrap(root).expect("no alias refers to the root"))
    }
}

fn malformed(path: &str, detail: impl std::fmt::Display) -> CodecError {
    CodecError::malformed(format!("{path}: {detail}"))
}

fn defined(id: usize, name: Option<String>) -> Result<Option<Anchor>, String> {
    if id == 0 {
        return Ok(None);
    }
    let name = name.ok_or("an anchored node's properties name no anchor")?;
    Ok(Some(Anchor {
        id,
        name: name.into(),
        refs: Rc::new(Cell::new(0)),
    }))
}

/// Skips a node's properties, its anchor and its tag in either order, and
/// the space and comments after them: returns where the node's content
/// starts and the anchor's name.
fn properties(
    text: &str,
    start: usize,
    end: usize,
    mut anchored: bool,
    mut tagged: bool,
) -> (usize, Option<String>) {
    let bytes = text.as_bytes();
    let token_end = |mut i: usize| {
        while i < bytes.len()
            && !matches!(
                bytes[i],
                b' ' | b'\t' | b'\r' | b'\n' | b',' | b'[' | b']' | b'{' | b'}'
            )
        {
            i += 1;
        }
        i
    };
    let mut name = None;
    let mut at = start;
    loop {
        match bytes.get(at) {
            Some(b'&') if anchored => {
                let to = token_end(at);
                name = Some(text[at + 1..to].to_string());
                (anchored, at) = (false, to);
            }
            Some(b'!') if tagged => (tagged, at) = (false, token_end(at)),
            _ => return (at, name),
        }
        while at < end {
            match bytes[at] {
                b' ' | b'\t' | b'\r' | b'\n' => at += 1,
                b'#' => at = line_end(text, at).min(end),
                _ => break,
            }
        }
    }
}

fn char_byte_offsets(text: &str) -> Option<Vec<usize>> {
    if text.is_ascii() {
        return None;
    }
    let mut table: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    table.push(text.len());
    Some(table)
}

fn flow_end(text: &str, from: usize, end_token: usize) -> usize {
    let bytes = text.as_bytes();
    let mut i = from;
    while i < end_token {
        match bytes[i] {
            b']' | b'}' => return i + 1,
            b'#' => i = line_end(text, i),
            _ => i += 1,
        }
    }
    end_token
}

fn quoted_end(text: &str, start: usize, end: usize) -> usize {
    let bytes = text.as_bytes();
    let quote = bytes[start];
    let mut i = start + 1;
    while i < end {
        match bytes[i] {
            b'\\' if quote == b'"' => i += 2,
            b'\'' if quote == b'\'' && bytes.get(i + 1) == Some(&b'\'') => i += 2,
            c if c == quote => return i + 1,
            _ => i += 1,
        }
    }
    end
}

fn block_end(text: &str, start: usize, end: usize) -> usize {
    let region = &text[start..end];
    if block_indicators(region).contains('+') {
        return region.rfind('\n').map_or(end, |i| start + i + 1);
    }
    let mut content_end = start;
    let mut offset = start;
    for line in region.split_inclusive('\n') {
        if !line.trim().is_empty() {
            content_end = offset + line.len();
        }
        offset += line.len();
    }
    content_end
}
