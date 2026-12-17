//! Table rows to the keyed graph: every node map's rows become nodes keyed
//! by their file and key values (a document row by its file and path), and
//! every relationship map's rows join their end columns to those keys.

use std::collections::HashMap;

use indexmap::IndexMap;
use relate_model::folder_codec::{CodecError, CodecGraph, CodecNode, CodecRel};
use relate_model::CypherValue;

use crate::declared::Raw;
use crate::keys::{show, KeyValue};
use crate::mapping::{End, Mapping, Prop};
use crate::rows::{self, Cells, Group, Source};
use crate::table::Table;

pub(crate) type Props = IndexMap<String, CypherValue>;

pub(crate) struct Row {
    pub group: usize,
    pub cells: Cells,
}

pub(crate) struct Element {
    pub map: usize,
    pub row: usize,
    pub key: String,
    pub values: Vec<KeyValue>,
    pub props: Props,
}

pub(crate) struct Link {
    pub map: usize,
    pub row: usize,
    pub join: Join,
}

/// What a relationship row joins: two decoded nodes, or, in a decode of
/// some files ([`Scope::Part`]), an end naming a node in an unread file.
pub(crate) enum Join {
    Nodes {
        start: usize,
        end: usize,
        props: Props,
    },
    Elsewhere,
}

/// Whether a decode reads the whole folder, or only some files where an end key may name no node.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Scope {
    Folder,
    Part,
}

pub(crate) struct Model<'a> {
    pub groups: Vec<Group<'a>>,
    pub rows: Vec<Row>,
    pub elements: Vec<Element>,
    pub links: Vec<Link>,
}

/// What one end of a relationship row joins.
enum Joined {
    Empty,
    Node(usize),
    Elsewhere,
}

/// The nodes of one type a key names, as an end resolves them.
enum Resolved {
    One(usize),
    None,
    Many,
}

/// Every element's index by its node type and key values.
type Index<'e> = HashMap<(&'e str, &'e [KeyValue]), Vec<usize>>;

impl<'a> Model<'a> {
    pub fn decode(
        sources: &'a [Source],
        mapping: &'a Mapping,
        scope: Scope,
    ) -> Result<Self, CodecError> {
        let (groups, rows) = read_rows(sources, mapping)?;
        let mut model = Self {
            groups,
            rows,
            elements: Vec::new(),
            links: Vec::new(),
        };
        model.elements = model.elements(sources, mapping)?;
        model.links(sources, mapping, scope)?;
        Ok(model)
    }

    pub fn group(&self, r: usize) -> &Group<'a> {
        &self.groups[self.rows[r].group]
    }

    pub fn place(&self, r: usize, sources: &[Source]) -> String {
        self.group(r).place(r, sources)
    }

    /// The rows of `table`, group by group.
    fn rows_of(&self, table: usize) -> impl Iterator<Item = usize> + '_ {
        self.groups
            .iter()
            .filter(move |g| g.table == table)
            .flat_map(Group::rows)
    }

    fn elements(&self, sources: &[Source], mapping: &Mapping) -> Result<Vec<Element>, CodecError> {
        let mut elements = Vec::new();
        for (m, map) in mapping.nodes.iter().enumerate() {
            for r in self.rows_of(map.table) {
                elements.push(self.element(sources, mapping, m, r)?);
            }
        }
        let mut keys: HashMap<&str, usize> = HashMap::new();
        for (i, element) in elements.iter().enumerate() {
            if let Some(other) = keys.insert(&element.key, i) {
                return Err(CodecError::malformed(format!(
                    "{}: the row keys node '{}', which the row at {} keys already",
                    self.place(element.row, sources),
                    element.key,
                    self.place(elements[other].row, sources)
                )));
            }
        }
        Ok(elements)
    }

    fn element(
        &self,
        sources: &[Source],
        mapping: &Mapping,
        m: usize,
        r: usize,
    ) -> Result<Element, CodecError> {
        let map = &mapping.nodes[m];
        let place = || self.place(r, sources);
        let owner = format!(":{}", map.label);
        let table = &mapping.tables[map.table];
        let props = props(&self.rows[r].cells, &map.props, table, &owner, place)?;
        let values = map
            .key
            .iter()
            .map(|k| {
                let name = &map.props[k.prop].name;
                let value = props.get(name).ok_or_else(|| {
                    CodecError::malformed(format!(
                        "{}: key property '{name}' of {owner} has no value",
                        place()
                    ))
                })?;
                k.kind.value(value).ok_or_else(|| {
                    CodecError::malformed(format!(
                        "{}: key property '{name}' of {owner} holds no {}",
                        place(),
                        k.kind.token()
                    ))
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let group = self.group(r);
        let key = table.key(
            &sources[group.source].path,
            || {
                group
                    .segs(r)
                    .expect("a document table's group holds document rows")
            },
            || Ok::<_, CodecError>(values.as_slice()),
        )?;
        Ok(Element {
            map: m,
            row: r,
            key,
            values,
            props,
        })
    }

    fn links(
        &mut self,
        sources: &[Source],
        mapping: &Mapping,
        scope: Scope,
    ) -> Result<(), CodecError> {
        let mut index: Index = HashMap::new();
        for (i, element) in self.elements.iter().enumerate() {
            index
                .entry((&mapping.nodes[element.map].node, &element.values))
                .or_default()
                .push(i);
        }
        let mut links = Vec::new();
        for (m, rel) in mapping.rels.iter().enumerate() {
            let owner = format!(":{} relationship", rel.rel_type);
            let table = &mapping.tables[rel.table];
            for r in self.rows_of(rel.table) {
                let fail = |detail: String| {
                    CodecError::malformed(format!("{}: {owner}: {detail}", self.place(r, sources)))
                };
                let join = |side: &str, end: &End| -> Result<Joined, CodecError> {
                    let Some(values) = end_values(&self.rows[r].cells, end, table)
                        .map_err(|e| fail(format!("{side} {e}")))?
                    else {
                        return Ok(Joined::Empty);
                    };
                    let named =
                        |e: &str| fail(format!("{side} key {} {e} :{}", show(&values), end.label));
                    match (self.resolve(&index, end, r, &values), scope) {
                        (Resolved::One(element), _) => Ok(Joined::Node(element)),
                        (Resolved::None, Scope::Part) => Ok(Joined::Elsewhere),
                        (Resolved::None, Scope::Folder) => Err(named("names no")),
                        (Resolved::Many, _) => Err(named("names more than one")),
                    }
                };
                let join = match (join("from", &rel.from)?, join("to", &rel.to)?) {
                    (Joined::Node(start), Joined::Node(end)) => Join::Nodes {
                        start,
                        end,
                        props: props(&self.rows[r].cells, &rel.props, table, &owner, || {
                            self.place(r, sources)
                        })?,
                    },
                    (Joined::Elsewhere, _) | (_, Joined::Elsewhere) => Join::Elsewhere,
                    _ => continue,
                };
                links.push(Link {
                    map: m,
                    row: r,
                    join,
                });
            }
        }
        self.links = links;
        Ok(())
    }

    /// The node of `end`'s type the key names: the one in the row's own
    /// file, else the only one anywhere.
    fn resolve(&self, index: &Index, end: &End, r: usize, values: &[KeyValue]) -> Resolved {
        let all = index
            .get(&(end.node.as_str(), values))
            .map_or(&[][..], Vec::as_slice);
        let source = self.group(r).source;
        let local: Vec<usize> = all
            .iter()
            .copied()
            .filter(|&i| self.group(self.elements[i].row).source == source)
            .collect();
        match (local.as_slice(), all) {
            ([one], _) | ([], [one]) => Resolved::One(*one),
            ([], []) => Resolved::None,
            _ => Resolved::Many,
        }
    }

    pub fn graph(&self, mapping: &Mapping) -> CodecGraph {
        CodecGraph {
            nodes: self
                .elements
                .iter()
                .map(|e| CodecNode {
                    key: e.key.clone(),
                    labels: vec![mapping.nodes[e.map].label.clone()],
                    props: e.props.clone(),
                })
                .collect(),
            rels: self
                .links
                .iter()
                .filter_map(|l| match &l.join {
                    Join::Nodes { start, end, props } => Some(CodecRel {
                        rel_type: mapping.rels[l.map].rel_type.clone(),
                        start: self.elements[*start].key.clone(),
                        end: self.elements[*end].key.clone(),
                        props: props.clone(),
                    }),
                    Join::Elsewhere => None,
                })
                .collect(),
        }
    }
}

/// Every table's groups, file by file, and their rows in one numbering.
fn read_rows<'a>(
    sources: &'a [Source],
    mapping: &'a Mapping,
) -> Result<(Vec<Group<'a>>, Vec<Row>), CodecError> {
    let mut groups = Vec::new();
    let mut rows = Vec::new();
    for (t, table) in mapping.tables.iter().enumerate() {
        for (s, source) in sources.iter().enumerate() {
            if table.claims(&source.path) {
                let (group, cells) = rows::read(sources, s, t, table, rows.len())?;
                rows.extend(cells.into_iter().map(|cells| Row {
                    group: groups.len(),
                    cells,
                }));
                groups.push(group);
            }
        }
    }
    Ok((groups, rows))
}

/// The mapped properties a row holds, each in its declared type. A
/// refusal names the place, property, column and types, never the cell.
fn props(
    cells: &Cells,
    mapped: &[Prop],
    table: &Table,
    owner: &str,
    place: impl Fn() -> String,
) -> Result<Props, CodecError> {
    let mut props = Props::new();
    for prop in mapped {
        let Some(raw) = &cells[prop.column] else {
            continue;
        };
        let value = prop.declared.read(raw).map_err(|misfit| {
            let item = misfit.item.map_or(String::new(), |i| format!(", item {i}"));
            CodecError::malformed(format!(
                "{}: property '{}' of {owner} (column '{}'{item}) {}",
                place(),
                prop.name,
                table.column_name(prop.column),
                misfit.detail
            ))
        })?;
        props.insert(prop.name.clone(), value);
    }
    Ok(props)
}

/// The end key a row's end columns hold; `None` when every one is empty.
fn end_values(cells: &Cells, end: &End, table: &Table) -> Result<Option<Vec<KeyValue>>, String> {
    let held: Vec<Option<&Raw>> = end
        .columns
        .iter()
        .map(|c| cells[c.column].as_ref())
        .collect();
    if held.iter().all(Option::is_none) {
        return Ok(None);
    }
    held.into_iter()
        .zip(&end.columns)
        .map(|(cell, column)| {
            let raw = cell.ok_or("key is partly empty")?;
            let value = column.declared.read(raw).map_err(|misfit| {
                format!(
                    "key (column '{}') {}",
                    table.column_name(column.column),
                    misfit.detail
                )
            })?;
            column
                .kind
                .value(&value)
                .ok_or_else(|| format!("key holds no {}", column.kind.token()))
        })
        .collect::<Result<_, _>>()
        .map(Some)
}
