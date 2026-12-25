use rustc_hash::FxHashMap;

use crate::error::{ImportError, Location, Result};
use crate::header::{
    group_text, infer, non_empty_name, parse_column, Cell, Column, IdType, ResolvedColumn,
    ScalarType,
};
use crate::row::{locate, Row};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Nodes,
    Rels,
}

impl Kind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Nodes => "nodes",
            Self::Rels => "relationships",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Sample<'a> {
    Text(&'a [Row]),
    Typed(&'a [Row]),
}

impl<'a> Sample<'a> {
    fn rows(self) -> &'a [Row] {
        match self {
            Self::Text(rows) | Self::Typed(rows) => rows,
        }
    }

    fn column_type(self, idx: usize) -> ScalarType {
        match self {
            Self::Text(rows) => infer(rows.iter().filter_map(|r| match r.cells.get(idx) {
                Some(Cell::Str(s)) => Some(s.as_str()),
                _ => None,
            })),
            Self::Typed(rows) => rows
                .iter()
                .filter_map(|r| r.cells.get(idx))
                .find_map(Cell::prop_type)
                .unwrap_or(ScalarType::String),
        }
    }
}

pub(crate) struct Endpoint {
    pub(crate) idx: usize,
    pub(crate) group: Option<String>,
    pub(crate) ty: IdType,
    pub(crate) display: String,
}

pub(crate) struct NodeKey {
    pub(crate) endpoint: Endpoint,
    pub(crate) name: Option<String>,
    /// The header names the id type, rather than the sample.
    declared: bool,
}

pub(crate) enum Shape {
    Node {
        key: NodeKey,
        labels: Vec<usize>,
    },
    Rel {
        start: Endpoint,
        end: Endpoint,
        types: Vec<usize>,
    },
}

/// The id groups the node files declared so far.
#[derive(Default)]
pub(crate) struct IdGroups {
    groups: FxHashMap<Option<String>, IdGroup>,
    /// The type `--id-type` sets for a group whose header names none.
    default_id: Option<IdType>,
}

struct IdGroup {
    gid: u32,
    ty: GroupType,
}

/// What the node files of an id group have settled about its id type.
#[derive(Clone, Copy)]
enum GroupType {
    /// Every file's ids were detected as this type.
    Sampled(IdType),
    /// A header names this type; every file agrees with it.
    Declared(IdType),
    /// Undeclared files hold ids of both types.
    Mixed,
}

impl GroupType {
    /// The group's type after a file whose id column settled to `ty`
    /// (`declared`: its header names it); `None` is a conflict with a
    /// declared type.
    fn with(self, ty: IdType, declared: bool) -> Option<Self> {
        match (self, declared) {
            (Self::Declared(t), _) => (t == ty).then_some(self),
            (Self::Sampled(t), true) => (t == ty).then_some(Self::Declared(ty)),
            (Self::Sampled(t), false) => Some(if t == ty { self } else { Self::Mixed }),
            (Self::Mixed, true) => None,
            (Self::Mixed, false) => Some(self),
        }
    }

    fn known(self) -> Option<IdType> {
        match self {
            Self::Sampled(t) | Self::Declared(t) => Some(t),
            Self::Mixed => None,
        }
    }
}

impl IdGroups {
    pub(crate) fn new(default_id: Option<IdType>) -> Self {
        Self {
            groups: FxHashMap::default(),
            default_id,
        }
    }

    /// Record a node file's id column and return its group's number. A
    /// declared type holds for the whole group: beside ids of the other type,
    /// an endpoint could match the wrong node.
    pub(crate) fn declare(&mut self, key: &NodeKey, file: &str) -> Result<u32> {
        let next = crate::codec::to_u32(self.groups.len());
        let id = &key.endpoint;
        let group = self.groups.entry(id.group.clone()).or_insert(IdGroup {
            gid: next,
            ty: if key.declared {
                GroupType::Declared(id.ty)
            } else {
                GroupType::Sampled(id.ty)
            },
        });
        group.ty = group.ty.with(id.ty, key.declared).ok_or_else(|| {
            bad_col(
                file,
                id.display.clone(),
                format!(
                    "id group '{}' has string ids in one file and int ids in another; write the same {{id-type:...}} on every node file of the group",
                    group_text(&id.group)
                ),
            )
        })?;
        Ok(group.gid)
    }

    pub(crate) fn gid(&self, group: &Option<String>) -> Option<u32> {
        self.groups.get(group).map(|g| g.gid)
    }

    fn id_type(&self, group: &Option<String>) -> Option<IdType> {
        self.groups.get(group).and_then(|g| g.ty.known())
    }

    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.groups.keys().map(group_text)
    }
}

pub(crate) struct Layout {
    pub(crate) columns: Vec<ResolvedColumn>,
    pub(crate) shape: Shape,
}

fn bad_file(file: &str, message: impl Into<String>) -> ImportError {
    ImportError::validation(locate(file), message.into())
}

fn bad_col(file: &str, column: String, message: impl Into<String>) -> ImportError {
    ImportError::validation(
        Location {
            file: file.to_string(),
            column: Some(column),
            line: None,
        },
        message.into(),
    )
}

fn implied_columns(
    kind: Kind,
    header: Option<&[String]>,
    width: usize,
    file: &str,
) -> Result<Vec<Column>> {
    let count = header.map_or(width, <[String]>::len);
    match (kind, count) {
        (Kind::Nodes, 1) => {
            let name = header
                .and_then(|h| h.first())
                .and_then(|n| non_empty_name(n))
                .map(str::to_string);
            Ok(vec![Column::Id {
                name,
                group: None,
                ty: None,
            }])
        }
        (Kind::Rels, 2) => Ok(vec![
            Column::StartId { group: None },
            Column::EndId { group: None },
        ]),
        (Kind::Nodes, _) => Err(bad_file(
            file,
            "cannot tell which column is the id; add a header such as id:ID(Label) (a one-column file needs none)",
        )),
        (Kind::Rels, _) => Err(bad_file(
            file,
            "cannot tell the endpoints; add a header such as :START_ID(A),:END_ID(B) (a two-column file needs none)",
        )),
    }
}

fn classify_columns(columns: &[ResolvedColumn], kind: Kind, file: &str) -> Result<Shape> {
    let mut ids = Vec::new();
    let mut starts = Vec::new();
    let mut ends = Vec::new();
    let mut extras = Vec::new();
    for (idx, col) in columns.iter().enumerate() {
        match (kind, col) {
            (Kind::Nodes, ResolvedColumn::Label) | (Kind::Rels, ResolvedColumn::Type) => {
                extras.push(idx);
            }
            (Kind::Nodes, ResolvedColumn::Type) | (Kind::Rels, ResolvedColumn::Label) => {
                return Err(bad_col(
                    file,
                    col.display_name(),
                    "a :LABEL column belongs in a node file and a :TYPE column in a relationship file",
                ));
            }
            (
                Kind::Nodes,
                ResolvedColumn::Id {
                    name,
                    group,
                    ty,
                    declared,
                },
            ) => ids.push(NodeKey {
                endpoint: Endpoint {
                    idx,
                    group: group.clone(),
                    ty: *ty,
                    display: col.display_name(),
                },
                name: name.clone(),
                declared: *declared,
            }),
            (Kind::Nodes, ResolvedColumn::StartId { .. } | ResolvedColumn::EndId { .. }) => {
                return Err(bad_col(
                    file,
                    col.display_name(),
                    "a :START_ID or :END_ID column belongs in a relationship file",
                ));
            }
            (Kind::Rels, ResolvedColumn::StartId { group, ty }) => starts.push(Endpoint {
                idx,
                group: group.clone(),
                ty: *ty,
                display: col.display_name(),
            }),
            (Kind::Rels, ResolvedColumn::EndId { group, ty }) => ends.push(Endpoint {
                idx,
                group: group.clone(),
                ty: *ty,
                display: col.display_name(),
            }),
            (Kind::Rels, ResolvedColumn::Id { .. }) => {
                return Err(bad_col(
                    file,
                    col.display_name(),
                    "an :ID column belongs in a node file",
                ));
            }
            (_, ResolvedColumn::Prop { .. } | ResolvedColumn::Ignore) => {}
        }
    }

    match kind {
        Kind::Nodes => {
            let Ok([key]): std::result::Result<[NodeKey; 1], _> = ids.try_into() else {
                return Err(bad_file(file, "a node file needs exactly one :ID column"));
            };
            Ok(Shape::Node {
                key,
                labels: extras,
            })
        }
        Kind::Rels => {
            let (Ok([start]), Ok([end])): (
                std::result::Result<[Endpoint; 1], _>,
                std::result::Result<[Endpoint; 1], _>,
            ) = (starts.try_into(), ends.try_into()) else {
                return Err(bad_file(
                    file,
                    "a relationship file needs one :START_ID and one :END_ID column",
                ));
            };
            Ok(Shape::Rel {
                start,
                end,
                types: extras,
            })
        }
    }
}

impl Layout {
    pub(crate) fn resolve(
        header: Option<&[String]>,
        sample: Sample<'_>,
        kind: Kind,
        file: &str,
        id_groups: &IdGroups,
    ) -> Result<Self> {
        let width = sample.rows().first().map_or(0, |r| r.cells.len());
        let parsed: Vec<Column> = match header {
            Some(fields) => fields
                .iter()
                .map(|f| parse_column(f))
                .collect::<std::result::Result<_, _>>()
                .map_err(|msg| bad_file(file, msg))?,
            None => Vec::new(),
        };
        let parsed = if parsed.iter().any(|c| !matches!(c, Column::Prop { .. })) {
            parsed
        } else {
            implied_columns(kind, header, width, file)?
        };
        let columns: Vec<ResolvedColumn> = parsed
            .into_iter()
            .enumerate()
            .map(|(i, col)| {
                col.resolve(
                    || sample.column_type(i),
                    |group| id_groups.id_type(group),
                    id_groups.default_id,
                )
                .map_err(|(col_name, bad_ty)| {
                    bad_col(
                        file,
                        col_name,
                        format!("the id must be an int or a string, not {}", bad_ty.name()),
                    )
                })
            })
            .collect::<Result<_>>()?;
        let shape = classify_columns(&columns, kind, file)?;
        Ok(Self { columns, shape })
    }
}
