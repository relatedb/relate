//! Document rows written back through the YAML and JSON edit kit: a
//! changed cell sets, adds or removes what its column path names, a
//! changed `$key` of the row's own entry renames it, a deleted row leaves
//! its collection, and a new row joins the collection its rows path and
//! bindings name. Every other binding is the row's place: a change to it
//! is refused unless it is where the edits leave the row. Item drops and
//! renames move later rows, which [`Moves`] follows.

use std::collections::{BTreeSet, HashMap, HashSet};

use indexmap::IndexMap;
use relate_codec_yaml::{inline, Context, Edits, ListItem, Node, Syntax};
use relate_model::folder_codec::CodecError;
use relate_model::CypherValue;

use super::{pin_file, unmovable, Batch, CellEdit, Cells, Placed, RowChange, Slot};
use crate::declared::{same, written};
use crate::keys::doc_key;
use crate::path::{child, descend, spell_segs, Located, Seg, Step};
use crate::refuse;
use crate::rows::Doc;
use crate::table::{Bound, DocCol, Wild};

/// A document group, as its rows path locates its rows.
pub(super) struct DocBatch<'b, 'm> {
    pub batch: Batch<'b, 'm>,
    pub rows: &'b [Step],
    pub columns: &'b [DocCol],
    pub nodes: &'b [Located<'b>],
}

/// Writes every group of one document, and answers where its kept and
/// new rows land.
pub(super) fn write(
    edits: &mut Edits,
    path: &str,
    doc: &Doc,
    batches: &[DocBatch],
) -> Result<Placed, CodecError> {
    let mut writer = Writer::new(path, doc, batches);
    for batch in batches {
        writer.table(edits, batch)?;
    }
    writer.flush(edits)
}

/// The item drops and entry renames in each collection, by its path.
#[derive(Default)]
struct Moves {
    drops: HashMap<Vec<Seg>, BTreeSet<usize>>,
    renames: HashMap<Vec<Seg>, HashMap<String, String>>,
}

impl Moves {
    fn relocate(&self, segs: &[Seg]) -> Vec<Seg> {
        let mut old = Vec::new();
        let mut new = Vec::new();
        for seg in segs {
            new.push(match seg {
                Seg::Member(name) => Seg::Member(
                    self.renames
                        .get(&old)
                        .and_then(|r| r.get(name))
                        .unwrap_or(name)
                        .clone(),
                ),
                Seg::Item(i) => {
                    Seg::Item(i - self.drops.get(&old).map_or(0, |d| d.range(..i).count()))
                }
            });
            old.push(seg.clone());
        }
        new
    }
}

type Members = IndexMap<String, Tree>;

enum Tree {
    Leaf(CypherValue),
    Map(Members),
}

impl Tree {
    fn set(&mut self, segs: &[Seg], value: CypherValue) -> Result<(), String> {
        let taken = || "two columns write one member".to_string();
        let Some((seg, rest)) = segs.split_first() else {
            return match self {
                Tree::Map(members) if members.is_empty() => {
                    *self = Tree::Leaf(value);
                    Ok(())
                }
                _ => Err(taken()),
            };
        };
        let Seg::Member(name) = seg else {
            return Err("only missing mapping members can be created".into());
        };
        let Tree::Map(members) = self else {
            return Err(taken());
        };
        members
            .entry(name.clone())
            .or_insert_with(|| Tree::Map(Members::new()))
            .set(rest, value)
    }

    fn merge(&mut self, other: Tree) -> Result<(), String> {
        match (self, other) {
            (Tree::Map(mine), Tree::Map(theirs)) => {
                for (name, tree) in theirs {
                    merge(mine, name, tree)?;
                }
                Ok(())
            }
            _ => Err("two changes write one member".into()),
        }
    }

    fn render(&self, syntax: Syntax) -> Result<String, CodecError> {
        match self {
            Tree::Leaf(value) => render(value, syntax),
            Tree::Map(members) => {
                let members = members
                    .iter()
                    .map(|(name, tree)| entry(name, tree, Context::Flow, syntax))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(format!("{{{}}}", members.join(", ")))
            }
        }
    }
}

/// `tree` added as member `name`, merged into what `members` holds there.
fn merge(members: &mut Members, name: String, tree: Tree) -> Result<(), String> {
    match members.get_mut(&name) {
        Some(held) => held.merge(tree).map_err(|e| format!("'{name}': {e}")),
        None => {
            members.insert(name, tree);
            Ok(())
        }
    }
}

fn render(value: &CypherValue, syntax: Syntax) -> Result<String, CodecError> {
    match value {
        CypherValue::List(items) => {
            let items = items
                .iter()
                .map(|item| inline(item, Context::Flow, syntax))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(format!("[{}]", items.join(", ")))
        }
        value => inline(value, Context::Flow, syntax),
    }
}

fn entry(name: &str, tree: &Tree, context: Context, syntax: Syntax) -> Result<String, CodecError> {
    Ok(format!(
        "{}: {}",
        inline(&CypherValue::Str(name.to_string()), context, syntax)?,
        tree.render(syntax)?
    ))
}

/// A kept row's cell bound to a wildcard of its rows path, set to the
/// name or index the row must hold there once the edits are made.
struct Pin {
    what: String,
    wild: Wild,
    segs: Vec<Seg>,
    value: Option<CypherValue>,
}

/// What one collection gains and loses.
struct Ops<'s> {
    node: &'s Node,
    drop: Vec<Seg>,
    entries: Members,
    items: Vec<Tree>,
}

struct Writer<'s> {
    path: &'s str,
    doc: &'s Doc,
    /// The deleted rows, by their paths.
    gone: HashSet<Vec<Seg>>,
    ops: IndexMap<Vec<Seg>, Ops<'s>>,
    /// Each kept and new row's path before the moves.
    placed: Vec<(Slot, Vec<Seg>)>,
    pins: Vec<Pin>,
    moves: Moves,
}

impl<'s> Writer<'s> {
    fn new(path: &'s str, doc: &'s Doc, batches: &[DocBatch]) -> Self {
        let gone = batches
            .iter()
            .flat_map(|b| {
                b.batch
                    .rows
                    .clone()
                    .zip(b.nodes)
                    .filter(|(r, _)| matches!(b.batch.changes.rows[*r], RowChange::Delete))
                    .map(|(_, at)| at.segs.clone())
            })
            .collect();
        Self {
            path,
            doc,
            gone,
            ops: IndexMap::new(),
            placed: Vec::new(),
            pins: Vec::new(),
            moves: Moves::default(),
        }
    }

    fn held(&self, segs: &[Seg]) -> &'s Node {
        descend(&self.doc.node, segs).expect("a row and its collections are in its document")
    }

    fn ops(&mut self, segs: &[Seg], node: &'s Node) -> &mut Ops<'s> {
        self.ops.entry(segs.to_vec()).or_insert_with(|| Ops {
            node,
            drop: Vec::new(),
            entries: Members::new(),
            items: Vec::new(),
        })
    }

    fn drop(&mut self, container: &[Seg], seg: &Seg) {
        let node = self.held(container);
        let ops = self.ops(container, node);
        if !ops.drop.contains(seg) {
            ops.drop.push(seg.clone());
        }
    }

    fn table(&mut self, edits: &mut Edits, part: &DocBatch) -> Result<(), CodecError> {
        let batch = &part.batch;
        let own_entry = |wild: &Wild| wild.bound == Bound::Key && wild.step + 1 == part.rows.len();
        for (at, r) in part.nodes.iter().zip(batch.rows.clone()) {
            let key = doc_key(&batch.source.path, part.rows, &at.segs);
            match &batch.changes.rows[r] {
                RowChange::Delete => {
                    self.delete(at, &key)?;
                    continue;
                }
                RowChange::Keep => {}
                RowChange::Write(cells) => {
                    for (c, (column, edit)) in part.columns.iter().zip(cells).enumerate() {
                        if let CellEdit::Keep = edit {
                            continue;
                        }
                        let what = format!("{key} column '{}'", batch.table.names[c]);
                        let value = edit.value();
                        match column {
                            DocCol::Path(segs) => self.write(edits, at, segs, value, &what)?,
                            DocCol::Wild(wild) if own_entry(wild) => {
                                self.rename(edits, at, value, &what)?
                            }
                            DocCol::Wild(wild) => self.pins.push(Pin {
                                what,
                                wild: *wild,
                                segs: at.segs.clone(),
                                value: value.cloned(),
                            }),
                            DocCol::File => pin_file(edit, &batch.source.path, || what)?,
                        }
                    }
                }
            }
            self.placed.push((Slot::Row(r), at.segs.clone()));
        }
        for &a in batch.new {
            self.add(a, part)?;
        }
        Ok(())
    }

    fn delete(&mut self, at: &Located, key: &str) -> Result<(), CodecError> {
        let Some((seg, container)) = at.segs.split_last() else {
            return Err(refuse(format!(
                "deleting '{key}' is not supported: its row is the whole file"
            )));
        };
        let buried = (1..at.segs.len()).any(|n| self.gone.contains(&at.segs[..n]));
        if !buried {
            self.drop(container, seg);
        }
        Ok(())
    }

    fn write(
        &mut self,
        edits: &mut Edits,
        at: &Located,
        path: &[Seg],
        value: Option<&CypherValue>,
        what: &str,
    ) -> Result<(), CodecError> {
        let value = value.map(written);
        let mut segs = at.segs.clone();
        let mut node = self.held(&segs);
        for (i, seg) in path.iter().enumerate() {
            if let Some(next) = child(node, seg) {
                node = next;
                segs.push(seg.clone());
                continue;
            }
            let Some(value) = value else {
                return Ok(());
            };
            if node.entries().is_none() {
                return Err(refuse(format!(
                    "{what}: {} is not a mapping",
                    spell_segs('$', &segs)
                )));
            }
            let Seg::Member(name) = seg else {
                return Err(refuse(format!(
                    "{what}: only missing mapping members can be created"
                )));
            };
            let mut tree = Tree::Map(Members::new());
            tree.set(&path[i + 1..], value.into_owned())
                .map_err(|e| refuse(format!("{what}: {e}")))?;
            let ops = self.ops(&segs, node);
            return merge(&mut ops.entries, name.clone(), tree)
                .map_err(|e| refuse(format!("{what}: {e}")));
        }
        let parent = segs
            .split_last()
            .map(|(seg, container)| (self.held(container), seg));
        match (value, segs.split_last()) {
            (Some(value), _) => set(edits, node, parent, &value, self.doc.syntax, what),
            (None, Some((seg, container))) if !path.is_empty() => {
                self.drop(container, seg);
                Ok(())
            }
            (None, _) => Err(refuse(format!(
                "{what}: the row's own value cannot be removed"
            ))),
        }
    }

    fn rename(
        &mut self,
        edits: &mut Edits,
        at: &Located,
        value: Option<&CypherValue>,
        what: &str,
    ) -> Result<(), CodecError> {
        let Some(CypherValue::Str(new)) = value else {
            return Err(refuse(format!(
                "{what} names the row's entry; it takes a string"
            )));
        };
        let Some((Seg::Member(old), container)) = at.segs.split_last() else {
            unreachable!("$key binds an entry name")
        };
        let map = self.held(container);
        let renames = self.moves.renames.entry(container.to_vec()).or_default();
        if map.get(new).is_some() || renames.values().any(|v| v == new) {
            return Err(refuse(format!("{what}: the name '{new}' is taken")));
        }
        let entry = map.entry(old).expect("the row's entry is in its mapping");
        edits.replace(
            entry.key(),
            what,
            inline(
                &CypherValue::Str(new.clone()),
                map.content_context(),
                self.doc.syntax,
            )?,
        )?;
        renames.insert(old.clone(), new.clone());
        Ok(())
    }

    fn add(&mut self, a: usize, part: &DocBatch) -> Result<(), CodecError> {
        let table = part.batch.table;
        let cells = &part.batch.changes.appends[a].row.cells;
        let what = format!("a new row of table '{}'", table.id);
        let fixed = || {
            refuse(format!(
                "{what}: its rows path names one fixed place; only a rows path ending in '.*' or '[*]' takes new rows"
            ))
        };
        let (last, outer) = part
            .rows
            .split_last()
            .filter(|(last, _)| last.is_wild())
            .ok_or_else(fixed)?;
        let bindings = Bindings {
            columns: part.columns,
            cells,
            what: &what,
        };
        let mut segs = Vec::new();
        let mut n = 0;
        for (step, at) in outer.iter().zip(0..) {
            segs.push(match step {
                Step::Member(name) => Seg::Member(name.clone()),
                Step::Item(i) => Seg::Item(*i),
                Step::Entries => Seg::Member(bindings.entry_name(n, at)?),
                Step::Items => Seg::Item(bindings.item_index(n, at)?),
            });
            n += usize::from(step.is_wild());
        }
        let path = self.path;
        let place = || format!("{path}#{}", spell_segs('$', &segs));
        let container = descend(&self.doc.node, &segs)
            .ok_or_else(|| refuse(format!("{what}: {} does not exist", place())))?;
        let tree = row_tree(part.columns, cells).map_err(|e| refuse(format!("{what}: {e}")))?;
        let last = match last {
            Step::Entries => {
                let name = bindings.entry_name(n, outer.len())?;
                if container.entries().is_none() {
                    return Err(refuse(format!("{what}: {} is not a mapping", place())));
                }
                let ops = self.ops(&segs, container);
                if container.get(&name).is_some() || ops.entries.contains_key(&name) {
                    return Err(refuse(format!(
                        "{what}: {} already holds '{name}'",
                        place()
                    )));
                }
                ops.entries.insert(name.clone(), tree);
                Seg::Member(name)
            }
            Step::Items => {
                let Some(items) = container.items() else {
                    return Err(refuse(format!("{what}: {} is not a list", place())));
                };
                let ops = self.ops(&segs, container);
                ops.items.push(tree);
                Seg::Item(items.len() + ops.items.len() - 1)
            }
            Step::Member(_) | Step::Item(_) => return Err(fixed()),
        };
        segs.push(last);
        self.placed.push((Slot::New(a), segs));
        Ok(())
    }

    fn flush(mut self, edits: &mut Edits) -> Result<Placed, CodecError> {
        let syntax = self.doc.syntax;
        for (segs, ops) in &self.ops {
            let items = ops.drop.iter().filter_map(|seg| match seg {
                Seg::Item(i) => Some(*i),
                Seg::Member(_) => None,
            });
            self.moves
                .drops
                .entry(segs.clone())
                .or_default()
                .extend(items);
        }
        for (segs, ops) in std::mem::take(&mut self.ops) {
            let what = format!("{}#{}", self.path, spell_segs('$', &segs));
            let Ops {
                node,
                drop,
                entries,
                items,
            } = ops;
            for seg in &drop {
                match seg {
                    Seg::Member(name) => edits.remove(node, &what, name)?,
                    Seg::Item(i) => edits.remove_item(node, &what, *i)?,
                }
            }
            let added = entries
                .iter()
                .map(|(name, tree)| entry(name, tree, node.content_context(), syntax))
                .collect::<Result<Vec<_>, _>>()?;
            edits.append(node, &what, &added)?;
            for tree in &items {
                edits.push_item(node, &what, &tree.render(syntax)?)?;
            }
        }
        for pin in &self.pins {
            let held = match (&self.moves.relocate(&pin.segs)[pin.wild.step], &pin.value) {
                (Seg::Member(name), Some(CypherValue::Str(value))) => name == value,
                (Seg::Item(i), Some(CypherValue::Int(value))) => {
                    i64::try_from(*i).is_ok_and(|i| i == *value)
                }
                _ => false,
            };
            if !held {
                return Err(unmovable(&pin.what, &pin.wild.to_string()));
            }
        }
        Ok(self
            .placed
            .iter()
            .map(|(slot, segs)| (*slot, self.moves.relocate(segs)))
            .collect())
    }
}

/// A new row's cells as the bindings of its rows path's wildcards.
struct Bindings<'c, 'm> {
    columns: &'c [DocCol],
    cells: &'c Cells<'m>,
    what: &'c str,
}

impl Bindings<'_, '_> {
    /// The value the first set cell binding `wild` holds.
    fn bound(&self, wild: Wild) -> Option<&CypherValue> {
        self.columns
            .iter()
            .zip(self.cells)
            .find_map(|(c, edit)| (*c == DocCol::Wild(wild)).then(|| edit.value()).flatten())
    }

    fn unbound(&self, n: usize) -> CodecError {
        refuse(format!(
            "{}: no column gives wildcard {n} of its rows path a value",
            self.what
        ))
    }

    /// The entry name the `n`-th wildcard, step `step`, binds.
    fn entry_name(&self, n: usize, step: usize) -> Result<String, CodecError> {
        match self.bound(Wild {
            bound: Bound::Key,
            n,
            step,
        }) {
            Some(CypherValue::Str(name)) => Ok(name.clone()),
            _ => Err(self.unbound(n)),
        }
    }

    /// The item index the `n`-th wildcard, step `step`, binds.
    fn item_index(&self, n: usize, step: usize) -> Result<usize, CodecError> {
        match self.bound(Wild {
            bound: Bound::Index,
            n,
            step,
        }) {
            Some(CypherValue::Int(i)) => usize::try_from(*i)
                .map_err(|_| refuse(format!("{}: index {i} is negative", self.what))),
            _ => Err(self.unbound(n)),
        }
    }
}

/// Writes `value` over `node`, which sits in `parent` under its segment.
fn set(
    edits: &mut Edits,
    node: &Node,
    parent: Option<(&Node, &Seg)>,
    value: &CypherValue,
    syntax: Syntax,
    what: &str,
) -> Result<(), CodecError> {
    match (value, node.items(), parent) {
        (CypherValue::List(new), Some(items), Some((map, Seg::Member(key))))
            if !node.is_flow() && !new.is_empty() =>
        {
            let mut unused: Vec<&Node> = items.collect();
            let list: Vec<ListItem> = new
                .iter()
                .map(|value| {
                    match unused
                        .iter()
                        .position(|n| n.typed().is_some_and(|held| same(&held, value)))
                    {
                        Some(at) => ListItem::Keep(unused.remove(at)),
                        None => ListItem::Write(value.clone()),
                    }
                })
                .collect();
            edits.set_list(map, what, key, &list)
        }
        (CypherValue::List(_), _, _) => edits.replace(node, what, render(value, syntax)?),
        (value, _, _) if node.scalar().is_some() => edits.set_scalar(node, what, value),
        (value, _, _) => edits.replace(node, what, render(value, syntax)?),
    }
}

fn row_tree(columns: &[DocCol], cells: &Cells) -> Result<Tree, String> {
    let mut tree = Tree::Map(Members::new());
    for (column, edit) in columns.iter().zip(cells) {
        if let (DocCol::Path(segs), CellEdit::Set { value, .. }) = (column, edit) {
            tree.set(segs, written(value).into_owned())?;
        }
    }
    Ok(tree)
}
