//! The plan: every graph node and relationship matched to its row, and
//! what differs as cell edits, deleted rows and new rows.

use std::collections::{HashMap, HashSet};

use relate_model::folder_codec::{CodecError, EncodeGraph, EncodeNode, EncodeRel};
use relate_model::CypherValue;

use super::{Append, CellEdit, Cells, Changes, NewRow, Placed, RowChange, Slot};
use crate::declared::Raw;
use crate::declared::{same, Declared};
use crate::decode::{Join, Model, Props};
use crate::mapping::{End, Host, Mapping, Side};
use crate::refuse;
use crate::rows::Source;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Ref {
    Old(usize),
    New(usize),
}

/// A node the graph adds: its node map, and the new row it takes.
struct Create<'p> {
    node: &'p EncodeNode,
    map: usize,
    row: usize,
}

type Rel<'p> = (Ref, Ref, &'p EncodeRel);

/// A row-hosted relationship map's rows against the graph's relationships.
struct Matched<'p> {
    /// Held links and the relationship each one writes.
    pairs: Vec<(usize, Rel<'p>)>,
    /// Held links no relationship matches.
    stale: Vec<usize>,
    /// Relationships no held link matches.
    fresh: Vec<Rel<'p>>,
}

/// Every graph node matched to its row: a kept element, or a new row.
struct Nodes<'p> {
    sources: &'p [Source],
    model: &'p Model<'p>,
    mapping: &'p Mapping,
    refs: HashMap<i64, Ref>,
    node_of: Vec<Option<&'p EncodeNode>>,
    creates: Vec<Create<'p>>,
}

impl<'p> Nodes<'p> {
    fn node(&self, at: Ref) -> &'p EncodeNode {
        match at {
            Ref::Old(i) => self.node_of[i].expect("a graph node's element is kept"),
            Ref::New(c) => self.creates[c].node,
        }
    }

    fn node_map(&self, at: Ref) -> usize {
        match at {
            Ref::Old(i) => self.model.elements[i].map,
            Ref::New(c) => self.creates[c].map,
        }
    }

    fn slot(&self, at: Ref) -> Slot {
        match at {
            Ref::Old(i) => Slot::Row(self.model.elements[i].row),
            Ref::New(c) => Slot::New(self.creates[c].row),
        }
    }

    fn describe(&self, at: Ref) -> String {
        match at {
            Ref::Old(i) => format!("'{}'", self.model.elements[i].key),
            Ref::New(c) => format!("a new :{}", self.mapping.nodes[self.creates[c].map].label),
        }
    }

    fn describe_rel(&self, start: Ref, end: Ref, rel_type: &str) -> String {
        format!(
            "({})-[:{rel_type}]->({})",
            self.describe(start),
            self.describe(end)
        )
    }

    fn key_props(&self, at: Ref) -> Result<Vec<CypherValue>, CodecError> {
        let map = &self.mapping.nodes[self.node_map(at)];
        let node = self.node(at);
        map.key_names()
            .map(|name| {
                node.props.get(name).cloned().ok_or_else(|| {
                    refuse(format!(
                        "{}: key property '{name}' has no value",
                        self.describe(at)
                    ))
                })
            })
            .collect()
    }
}

/// The changes the graph makes to the files, and where its nodes are.
pub(super) struct Plan<'p> {
    pub changes: Changes<'p>,
    nodes: Nodes<'p>,
}

/// Matches every node and relationship of `graph` to its row, and plans
/// what differs as changes.
pub(super) fn plan<'p>(
    sources: &'p [Source],
    model: &'p Model<'p>,
    mapping: &'p Mapping,
    graph: &'p EncodeGraph,
) -> Result<Plan<'p>, CodecError> {
    let mut planner = Planner::new(sources, model, mapping, graph)?;
    planner.match_nodes()?;
    planner.rels(graph)?;
    planner.settle()
}

struct Planner<'p> {
    nodes: Nodes<'p>,
    rows: Vec<RowChange<'p>>,
    new: Vec<NewRow<'p>>,
}

impl<'p> Planner<'p> {
    fn new(
        sources: &'p [Source],
        model: &'p Model<'p>,
        mapping: &'p Mapping,
        graph: &'p EncodeGraph,
    ) -> Result<Self, CodecError> {
        let by_key: HashMap<&str, usize> = model
            .elements
            .iter()
            .enumerate()
            .map(|(i, e)| (e.key.as_str(), i))
            .collect();
        let mut planner = Self {
            nodes: Nodes {
                sources,
                model,
                mapping,
                refs: HashMap::new(),
                node_of: vec![None; model.elements.len()],
                creates: Vec::new(),
            },
            rows: model.rows.iter().map(|_| RowChange::Keep).collect(),
            new: Vec::new(),
        };
        for node in &graph.nodes {
            let at = match &node.key {
                Some(key) => {
                    let i = *by_key
                        .get(key.as_str())
                        .ok_or_else(|| refuse(format!("'{key}' no longer matches the files")))?;
                    if planner.nodes.node_of[i].replace(node).is_some() {
                        return Err(refuse(format!("two nodes stand for '{key}'")));
                    }
                    Ref::Old(i)
                }
                None => {
                    let map = mapping.node_map_of(&node.labels)?;
                    let row = planner.append(mapping.nodes[map].table);
                    planner.nodes.creates.push(Create { node, map, row });
                    Ref::New(planner.nodes.creates.len() - 1)
                }
            };
            planner.nodes.refs.insert(node.id, at);
        }
        Ok(planner)
    }

    fn table_of(&self, slot: Slot) -> usize {
        match slot {
            Slot::Row(r) => self.nodes.model.group(r).table,
            Slot::New(a) => self.new[a].table,
        }
    }

    /// The edits of `slot`'s cells; `None` for a deleted row, whose edits
    /// the delete supersedes.
    fn cells(&mut self, slot: Slot) -> Option<&mut Cells<'p>> {
        let width = self.nodes.mapping.tables[self.table_of(slot)].column_count();
        match slot {
            Slot::Row(r) => {
                let change = &mut self.rows[r];
                if let RowChange::Keep = change {
                    *change = RowChange::Write(keep(width));
                }
                match change {
                    RowChange::Write(cells) => Some(cells),
                    RowChange::Delete | RowChange::Keep => None,
                }
            }
            Slot::New(a) => Some(&mut self.new[a].cells),
        }
    }

    fn set(
        &mut self,
        slot: Slot,
        column: usize,
        value: Option<CypherValue>,
        declared: &'p Declared,
        what: &str,
    ) -> Result<(), CodecError> {
        let mapping = self.nodes.mapping;
        let name = mapping.tables[self.table_of(slot)].column_name(column);
        let edit = match value {
            Some(value) => CellEdit::Set { value, declared },
            None => CellEdit::Clear,
        };
        let Some(cells) = self.cells(slot) else {
            return Ok(());
        };
        let agree = match (&cells[column], &edit) {
            (CellEdit::Keep, _) | (CellEdit::Clear, CellEdit::Clear) => true,
            (CellEdit::Set { value: a, .. }, CellEdit::Set { value: b, .. }) => same(a, b),
            _ => false,
        };
        if !agree {
            return Err(refuse(format!(
                "{what}: two changes write different values into column '{name}'"
            )));
        }
        cells[column] = edit;
        Ok(())
    }

    fn append(&mut self, table: usize) -> usize {
        let width = self.nodes.mapping.tables[table].column_count();
        self.new.push(NewRow {
            table,
            cells: keep(width),
        });
        self.new.len() - 1
    }

    fn node_cells(&mut self, at: Ref) -> Result<(), CodecError> {
        let mapping = self.nodes.mapping;
        let node = self.nodes.node(at);
        let map = &mapping.nodes[self.nodes.node_map(at)];
        let what = self.nodes.describe(at);
        if node.labels != [map.label.as_str()] {
            return Err(refuse(format!("{what} cannot change its labels")));
        }
        if let Some(name) = node
            .props
            .keys()
            .find(|k| !map.props.iter().any(|p| &p.name == *k))
        {
            return Err(refuse(format!("{what}: property '{name}' is not mapped")));
        }
        let slot = self.nodes.slot(at);
        for prop in &map.props {
            let value = node.props.get(&prop.name).cloned();
            self.set(slot, prop.column, value, &prop.declared, &what)?;
        }
        Ok(())
    }

    fn match_nodes(&mut self) -> Result<(), CodecError> {
        let model = self.nodes.model;
        for (i, element) in model.elements.iter().enumerate() {
            match self.nodes.node_of[i] {
                Some(_) => self.node_cells(Ref::Old(i))?,
                None => self.rows[element.row] = RowChange::Delete,
            }
        }
        for c in 0..self.nodes.creates.len() {
            self.node_cells(Ref::New(c))?;
        }
        Ok(())
    }

    fn end_cells(
        &mut self,
        slot: Slot,
        end: &'p End,
        other: Option<Ref>,
        what: &str,
    ) -> Result<(), CodecError> {
        let key = other.map(|o| self.nodes.key_props(o)).transpose()?;
        for (i, column) in end.columns.iter().enumerate() {
            let value = key.as_ref().map(|k| k[i].clone());
            self.set(slot, column.column, value, &column.declared, what)?;
        }
        Ok(())
    }

    fn rel_cells(
        &mut self,
        slot: Slot,
        m: usize,
        rel: Option<&EncodeRel>,
        what: &str,
    ) -> Result<(), CodecError> {
        let map = &self.nodes.mapping.rels[m];
        if let Some(name) = rel.and_then(|rel| {
            rel.props
                .keys()
                .find(|k| !map.props.iter().any(|p| &p.name == *k))
        }) {
            return Err(refuse(format!("{what}: property '{name}' is not mapped")));
        }
        for prop in &map.props {
            let value = rel.and_then(|r| r.props.get(&prop.name).cloned());
            self.set(slot, prop.column, value, &prop.declared, what)?;
        }
        Ok(())
    }

    fn rels(&mut self, graph: &'p EncodeGraph) -> Result<(), CodecError> {
        let mut by_map: Vec<Vec<Rel<'p>>> =
            self.nodes.mapping.rels.iter().map(|_| Vec::new()).collect();
        for rel in &graph.rels {
            let end = |id: i64| {
                self.nodes.refs.get(&id).copied().ok_or_else(|| {
                    refuse(format!(
                        "relationship {} names node {id}, which the graph does not hold",
                        rel.id
                    ))
                })
            };
            let (start, stop) = (end(rel.start)?, end(rel.end)?);
            let m = self.rel_map(rel, start, stop)?;
            by_map[m].push((start, stop, rel));
        }
        for (m, rels) in by_map.into_iter().enumerate() {
            match self.nodes.mapping.rels[m].host {
                Host::Own { side, node_map } => self.own(m, side, node_map, rels)?,
                Host::Rows => self.rows(m, rels)?,
                Host::Shared => self.shared(m, rels)?,
            }
        }
        Ok(())
    }

    fn rel_map(&self, rel: &EncodeRel, start: Ref, end: Ref) -> Result<usize, CodecError> {
        let from = &self.nodes.mapping.nodes[self.nodes.node_map(start)].node;
        let to = &self.nodes.mapping.nodes[self.nodes.node_map(end)].node;
        let fits: Vec<usize> = (0..self.nodes.mapping.rels.len())
            .filter(|&m| self.nodes.mapping.rels[m].fits(&rel.rel_type, from, to))
            .collect();
        let what = || self.nodes.describe_rel(start, end, &rel.rel_type);
        if let [m] = fits.as_slice() {
            return Ok(*m);
        }
        if fits.is_empty() {
            return Err(refuse(format!(
                "{}: no RELATIONSHIP mapping writes it",
                what()
            )));
        }
        let mut held: Vec<usize> = self
            .nodes
            .model
            .links
            .iter()
            .filter(|l| {
                fits.contains(&l.map)
                    && matches!(l.join, Join::Nodes { start: s, end: e, .. }
                        if Ref::Old(s) == start && Ref::Old(e) == end)
            })
            .map(|l| l.map)
            .collect();
        held.dedup();
        match held.as_slice() {
            [m] => Ok(*m),
            _ => Err(refuse(format!(
                "{}: more than one RELATIONSHIP mapping could write it",
                what()
            ))),
        }
    }

    fn own(
        &mut self,
        m: usize,
        side: Side,
        node_map: usize,
        rels: Vec<Rel<'p>>,
    ) -> Result<(), CodecError> {
        let mapping = self.nodes.mapping;
        let map = &mapping.rels[m];
        let other_end = match side {
            Side::From => &map.to,
            Side::To => &map.from,
        };
        let mut held: HashMap<Ref, (Ref, &EncodeRel)> = HashMap::new();
        for (start, end, rel) in rels {
            let (own, other) = match side {
                Side::From => (start, end),
                Side::To => (end, start),
            };
            let what = self.nodes.describe_rel(start, end, &rel.rel_type);
            if self.nodes.node_map(own) != node_map {
                return Err(refuse(format!(
                    "{what}: table '{}' holds it in its :{} rows, and {} is mapped from another table",
                    mapping.tables[map.table].id,
                    mapping.nodes[node_map].label,
                    self.nodes.describe(own)
                )));
            }
            if held.insert(own, (other, rel)).is_some() {
                return Err(refuse(format!(
                    "{}: its row holds one :{} relationship, and the graph gives it several",
                    self.nodes.describe(own),
                    map.rel_type
                )));
            }
        }
        let kept = (0..self.nodes.model.elements.len())
            .filter(|&i| {
                self.nodes.model.elements[i].map == node_map && self.nodes.node_of[i].is_some()
            })
            .map(Ref::Old);
        let created = (0..self.nodes.creates.len())
            .filter(|&c| self.nodes.creates[c].map == node_map)
            .map(Ref::New);
        let owners: Vec<Ref> = kept.chain(created).collect();
        let elsewhere: HashSet<usize> = self
            .nodes
            .model
            .links
            .iter()
            .filter(|l| l.map == m && matches!(l.join, Join::Elsewhere))
            .map(|l| l.row)
            .collect();
        for own in owners {
            let slot = self.nodes.slot(own);
            let found = held.get(&own).copied();
            if found.is_none() && matches!(slot, Slot::Row(r) if elsewhere.contains(&r)) {
                continue;
            }
            let what = format!(
                "{}'s :{} relationship",
                self.nodes.describe(own),
                map.rel_type
            );
            self.end_cells(slot, other_end, found.map(|(other, _)| other), &what)?;
            self.rel_cells(slot, m, found.map(|(_, rel)| rel), &what)?;
        }
        Ok(())
    }

    /// The map's held links against `rels`: same ends and properties
    /// first, then same ends.
    fn matched(&self, m: usize, rels: Vec<Rel<'p>>) -> Matched<'p> {
        let model = self.nodes.model;
        let mut by_ends: HashMap<(Ref, Ref), Vec<(usize, &Props)>> = HashMap::new();
        for (l, link) in model.links.iter().enumerate() {
            if let (true, Join::Nodes { start, end, props }) = (link.map == m, &link.join) {
                by_ends
                    .entry((Ref::Old(*start), Ref::Old(*end)))
                    .or_default()
                    .push((l, props));
            }
        }
        let mut pairs = Vec::new();
        let mut rest = Vec::new();
        for (start, end, rel) in rels {
            let exact = by_ends.get_mut(&(start, end)).and_then(|held| {
                let at = held
                    .iter()
                    .position(|(_, props)| super::same_props(props, &rel.props))?;
                Some(held.remove(at).0)
            });
            match exact {
                Some(l) => pairs.push((l, (start, end, rel))),
                None => rest.push((start, end, rel)),
            }
        }
        let mut fresh = Vec::new();
        for (start, end, rel) in rest {
            match by_ends.get_mut(&(start, end)).and_then(|held| held.pop()) {
                Some((l, _)) => pairs.push((l, (start, end, rel))),
                None => fresh.push((start, end, rel)),
            }
        }
        Matched {
            pairs,
            stale: by_ends.into_values().flatten().map(|(l, _)| l).collect(),
            fresh,
        }
    }

    fn rows(&mut self, m: usize, rels: Vec<Rel<'p>>) -> Result<(), CodecError> {
        let Matched {
            pairs,
            stale,
            fresh,
        } = self.matched(m, rels);
        for l in stale {
            self.rows[self.nodes.model.links[l].row] = RowChange::Delete;
        }
        for (l, rel) in pairs {
            self.link_cells(Slot::Row(self.nodes.model.links[l].row), m, rel)?;
        }
        for rel in fresh {
            let slot = Slot::New(self.append(self.nodes.mapping.rels[m].table));
            self.link_cells(slot, m, rel)?;
        }
        Ok(())
    }

    fn shared(&mut self, m: usize, rels: Vec<Rel<'p>>) -> Result<(), CodecError> {
        let Matched {
            pairs,
            stale,
            fresh,
        } = self.matched(m, rels);
        if !(stale.is_empty() && fresh.is_empty()) {
            let map = &self.nodes.mapping.rels[m];
            return Err(refuse(format!(
                "table '{}' keys a node neither end of :{} is; its rows cannot be added or removed",
                self.nodes.mapping.tables[map.table].id, map.rel_type
            )));
        }
        for (l, rel) in pairs {
            self.link_cells(Slot::Row(self.nodes.model.links[l].row), m, rel)?;
        }
        Ok(())
    }

    fn link_cells(
        &mut self,
        slot: Slot,
        m: usize,
        (start, end, rel): Rel<'p>,
    ) -> Result<(), CodecError> {
        let map = &self.nodes.mapping.rels[m];
        let what = self.nodes.describe_rel(start, end, &map.rel_type);
        self.end_cells(slot, &map.from, Some(start), &what)?;
        self.end_cells(slot, &map.to, Some(end), &what)?;
        self.rel_cells(slot, m, Some(rel), &what)
    }

    /// The plan as changes: cell edits that leave a cell as it reads
    /// kept, and every new row placed in its source.
    fn settle(self) -> Result<Plan<'p>, CodecError> {
        let Planner {
            nodes,
            mut rows,
            new,
        } = self;
        for (change, row) in rows.iter_mut().zip(&nodes.model.rows) {
            if let RowChange::Write(cells) = change {
                for (edit, held) in cells.iter_mut().zip(&row.cells) {
                    if holds(held.as_ref(), edit) {
                        *edit = CellEdit::Keep;
                    }
                }
            }
        }
        let mut by_group = vec![Vec::new(); nodes.model.groups.len()];
        let mut appends = Vec::with_capacity(new.len());
        for row in new {
            let source = nodes.file_for(&row)?;
            let group = nodes
                .model
                .groups
                .iter()
                .position(|g| g.table == row.table && g.source == source)
                .expect("a placed row's table and source name a model group");
            by_group[group].push(appends.len());
            appends.push(Append { source, row });
        }
        Ok(Plan {
            changes: Changes {
                rows,
                appends,
                by_group,
            },
            nodes,
        })
    }
}

impl Nodes<'_> {
    fn file_for(&self, row: &NewRow) -> Result<usize, CodecError> {
        let table = &self.mapping.tables[row.table];
        let what = format!("a new row of table '{}'", table.id);
        let named = match table.file_column() {
            Some(c) => table
                .named_file(c, row.cells[c].value())
                .map_err(|e| refuse(format!("{what}: {e}")))?,
            None => None,
        };
        let read: Vec<usize> = (0..self.sources.len())
            .filter(|&s| table.claims(&self.sources[s].path))
            .collect();
        match (table.placement(named), read.as_slice()) {
            (Some(path), _) => read
                .iter()
                .copied()
                .find(|&s| self.sources[s].path == path)
                .ok_or_else(|| {
                    refuse(format!(
                        "{what} goes in '{path}', which is not among the files read"
                    ))
                }),
            (None, [one]) => Ok(*one),
            (None, _) => Err(refuse(format!(
                "{what} has no file to go in: the table reads {} files; map a $file column to name one",
                read.len()
            ))),
        }
    }
}

impl Plan<'_> {
    /// The key node `id` has once the edits are made.
    pub fn key(&self, id: i64, placed: &Placed) -> Result<String, CodecError> {
        let nodes = &self.nodes;
        let at = nodes.refs[&id];
        let slot = nodes.slot(at);
        let (table, source) = match slot {
            Slot::Row(r) => {
                let group = nodes.model.group(r);
                (group.table, group.source)
            }
            Slot::New(a) => {
                let append = &self.changes.appends[a];
                (append.row.table, append.source)
            }
        };
        let segs = || {
            placed
                .get(&slot)
                .expect("the document writer places every kept and new row")
                .as_slice()
        };
        let values = || {
            let map = &nodes.mapping.nodes[nodes.node_map(at)];
            map.key
                .iter()
                .zip(nodes.key_props(at)?)
                .map(|(k, value)| {
                    k.kind.value(&value).ok_or_else(|| {
                        refuse(format!(
                            "{}: key property '{}' holds no {}",
                            nodes.describe(at),
                            map.props[k.prop].name,
                            k.kind.token()
                        ))
                    })
                })
                .collect::<Result<Vec<_>, _>>()
        };
        nodes.mapping.tables[table].key(&nodes.sources[source].path, segs, values)
    }
}

fn keep<'m>(width: usize) -> Cells<'m> {
    (0..width).map(|_| CellEdit::Keep).collect()
}

/// Whether the edit leaves the cell as it reads.
fn holds(held: Option<&Raw>, edit: &CellEdit) -> bool {
    match (held, edit) {
        (None, CellEdit::Clear) => true,
        (Some(raw), CellEdit::Set { value, declared }) => {
            declared.read(raw).is_ok_and(|v| same(&v, value))
        }
        _ => false,
    }
}
