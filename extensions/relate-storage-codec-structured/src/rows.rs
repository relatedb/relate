//! Mapped files read through their tables' views. Each table's rows in
//! one file are a group, every row located as its view reads it.

mod csv;
mod source;

use std::ops::Range;

use relate_codec_yaml::Node;
use relate_model::folder_codec::CodecError;
use relate_model::CypherValue;

pub(crate) use self::csv::Layout;
pub(crate) use self::source::{sources, Doc, Source};
use crate::declared::Raw;
use crate::keys::doc_key;
use crate::lines::{self, Line, Template};
use crate::path::{descend, select, spell_segs, Located, Seg, Step};
use crate::table::{Column, DocCol, Hole, Table, TextCol, View};

/// One cell per table column; `None` where the row holds none.
pub(crate) type Cells = Vec<Option<Raw>>;

pub(crate) enum TextKind<'a> {
    Csv {
        layout: Layout<'a>,
    },
    Lines {
        template: &'a Template<usize>,
        columns: &'a [Column<TextCol<Hole>>],
        lines: Vec<Line>,
    },
}

pub(crate) struct DocGroup<'a> {
    pub doc: &'a Doc,
    pub rows: &'a [Step],
    pub columns: &'a [Column<DocCol>],
    pub nodes: Vec<Located<'a>>,
}

/// A group's rows as its view locates them: CSV records (all of the
/// scan's), template lines, or the nodes the rows path selects.
pub(crate) enum Kind<'a> {
    Text(TextKind<'a>),
    Doc(DocGroup<'a>),
}

impl Kind<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Text(TextKind::Csv { layout }) => layout.records().len(),
            Self::Text(TextKind::Lines { lines, .. }) => lines.len(),
            Self::Doc(group) => group.nodes.len(),
        }
    }
}

/// One table's rows in one file.
pub(crate) struct Group<'a> {
    pub table: usize,
    pub source: usize,
    /// The model index of its first row; the rest follow in order.
    pub first: usize,
    pub kind: Kind<'a>,
}

impl Group<'_> {
    /// Row `r`'s concrete path in its document; `None` for a text row.
    pub fn segs(&self, r: usize) -> Option<&[Seg]> {
        match &self.kind {
            Kind::Doc(group) => Some(&group.nodes[r - self.first].segs),
            Kind::Text(_) => None,
        }
    }

    pub fn rows(&self) -> Range<usize> {
        self.first..self.first + self.kind.len()
    }

    /// Where row `r` lies, for a message: `file:line`, or a document row's key.
    pub fn place(&self, r: usize, sources: &[Source]) -> String {
        let source = &sources[self.source];
        let i = r - self.first;
        match &self.kind {
            Kind::Text(TextKind::Csv { layout }) => source.at(layout.records()[i].span.start),
            Kind::Text(TextKind::Lines { lines, .. }) => source.at(lines[i].span.start),
            Kind::Doc(group) => doc_key(&source.path, group.rows, &group.nodes[i].segs),
        }
    }
}

/// Every row of `table` (the `t`-th) in `sources[source]`, numbered from
/// `first`: the group, and each row's cells.
pub(crate) fn read<'a>(
    sources: &'a [Source],
    source: usize,
    t: usize,
    table: &'a Table,
    first: usize,
) -> Result<(Group<'a>, Vec<Cells>), CodecError> {
    let src = &sources[source];
    let (kind, cells) = match &table.view {
        View::Csv { columns } => self::csv::csv_rows(src, table, columns)?,
        View::Lines {
            template,
            skip,
            columns,
        } => {
            let lines = lines::scan(&src.text, template, skip.as_ref());
            let cells = lines
                .iter()
                .map(|line| line_cells(src, line, columns))
                .collect();
            let kind = Kind::Text(TextKind::Lines {
                template,
                columns,
                lines,
            });
            (kind, cells)
        }
        View::Doc { rows, columns, .. } => doc_rows(src, table, rows, columns)?,
    };
    let group = Group {
        table: t,
        source,
        first,
        kind,
    };
    Ok((group, cells))
}

fn file_cell(src: &Source) -> Option<Raw> {
    Some(Raw::Text(src.path.clone()))
}

fn line_cells(src: &Source, line: &Line, columns: &[Column<TextCol<Hole>>]) -> Cells {
    columns
        .iter()
        .map(|column| match column.binding {
            TextCol::Field(Hole(hole)) => {
                let text = &src.text[line.holes[hole].clone()];
                (!text.is_empty()).then(|| Raw::Text(text.to_string()))
            }
            TextCol::File => file_cell(src),
        })
        .collect()
}

fn doc_rows<'a>(
    src: &'a Source,
    table: &Table,
    rows: &'a [Step],
    columns: &'a [Column<DocCol>],
) -> Result<(Kind<'a>, Vec<Cells>), CodecError> {
    let doc = src.doc()?;
    let path = src.path.as_str();
    let fail = |at: String, detail: String| CodecError::malformed(format!("{at}: {detail}"));
    let nodes =
        select(&doc.node, rows).map_err(|e| fail(format!("{path} (table '{}')", table.id), e))?;
    let mut out = Vec::new();
    for located in &nodes {
        let key = doc_key(path, rows, &located.segs);
        let mut cells = Vec::new();
        for column in columns {
            cells.push(match &column.binding {
                DocCol::Path(segs) => {
                    let at = format!("{key}{}", &spell_segs('@', segs)[1..]);
                    cell(located, segs)
                        .map_err(|e| fail(at, format!("column '{}' {e}", column.name)))?
                }
                DocCol::Wild(wild) => Some(bound(&located.segs[wild.step])),
                DocCol::File => file_cell(src),
            });
        }
        out.push(cells);
    }
    let kind = Kind::Doc(DocGroup {
        doc,
        rows,
        columns,
        nodes,
    });
    Ok((kind, out))
}

/// The cell a wildcard binds: the entry name a `.*` step selected, or the
/// item index a `[*]` step did.
fn bound(seg: &Seg) -> Raw {
    match seg {
        Seg::Member(name) => Raw::Text(name.clone()),
        Seg::Item(i) => Raw::Value(CypherValue::Int(
            i64::try_from(*i).expect("an item index fits an INTEGER"),
        )),
    }
}

/// The cell `segs` names under a document row: a scalar, or a list of
/// scalars; `None` when absent or null.
fn cell(row: &Located, segs: &[Seg]) -> Result<Option<Raw>, String> {
    let Some(node) = descend(row.node, segs) else {
        return Ok(None);
    };
    let Some(items) = node.items() else {
        return Ok(scalar(node)?.map(Raw::Value));
    };
    let items = items
        .map(|item| scalar(item)?.ok_or_else(|| "holds a list with a null".to_string()))
        .collect::<Result<_, _>>()?;
    Ok(Some(Raw::Value(CypherValue::List(items))))
}

fn scalar(node: &Node) -> Result<Option<CypherValue>, String> {
    match node.typed() {
        Some(CypherValue::Null) => Ok(None),
        Some(value) => Ok(Some(value)),
        None if node.items().is_some() => Err("holds a nested list".into()),
        None => Err("holds a mapping".into()),
    }
}
