//! Mapped files read through their tables' views. Each table's rows in
//! one file are a group, every row located as its view reads it.

use std::cell::OnceCell;
use std::ops::Range;

use relate_codec_yaml::{Node, Syntax};
use relate_model::folder_codec::{CodecError, FolderFile};
use relate_model::CypherValue;

use crate::csv::{self, Csv};
use crate::declared::Raw;
use crate::keys::doc_key;
use crate::lines::{self, Line, Template};
use crate::mapping::Mapping;
use crate::path::{descend, select, spell_segs, Located, Seg, Step};
use crate::table::{DocCol, RecordField, Table, TextCol, View};

/// A parsed document and the syntax it is written back in.
pub(crate) struct Doc {
    pub syntax: Syntax,
    pub node: Node,
}

/// A mapped file: its text, and the parses its tables' views need, each
/// made when a table first reads it.
pub(crate) struct Source {
    /// Its index among the folder's files.
    pub file: usize,
    pub path: String,
    pub text: String,
    csv: OnceCell<Csv>,
    doc: OnceCell<Doc>,
}

impl Source {
    fn csv(&self) -> Result<&Csv, CodecError> {
        if let Some(csv) = self.csv.get() {
            return Ok(csv);
        }
        let csv = csv::scan(&self.path, &self.text)?;
        Ok(self.csv.get_or_init(|| csv))
    }

    /// The document, written back in `syntax`: every table reading it as
    /// a document must agree on its syntax.
    fn doc(&self, syntax: Syntax) -> Result<&Doc, CodecError> {
        let doc = match self.doc.get() {
            Some(doc) => doc,
            None => {
                let node = relate_codec_yaml::parse(&self.path, &self.text)?;
                self.doc.get_or_init(|| Doc { syntax, node })
            }
        };
        if doc.syntax != syntax {
            return Err(CodecError::malformed(format!(
                "{}: one table reads it as {} and another as {}",
                self.path,
                syntax_name(doc.syntax),
                syntax_name(syntax)
            )));
        }
        Ok(doc)
    }

    /// `file:line` of the byte at `pos`.
    pub fn at(&self, pos: usize) -> String {
        csv::locate(&self.path, &self.text, pos)
    }
}

pub(crate) fn sources(files: &[FolderFile], mapping: &Mapping) -> Result<Vec<Source>, CodecError> {
    let mut sources = Vec::new();
    for (file, folder_file) in files.iter().enumerate() {
        let path = &folder_file.path;
        if !mapping.claims(path) {
            continue;
        }
        let text = String::from_utf8(folder_file.bytes.clone())
            .map_err(|_| CodecError::malformed(format!("{path}: is not UTF-8")))?;
        sources.push(Source {
            file,
            path: path.clone(),
            text,
            csv: OnceCell::new(),
            doc: OnceCell::new(),
        });
    }
    Ok(sources)
}

fn syntax_name(syntax: Syntax) -> &'static str {
    match syntax {
        Syntax::Json => "JSON",
        Syntax::Yaml => "YAML",
    }
}

/// One cell per table column; `None` where the row holds none.
pub(crate) type Cells = Vec<Option<Raw>>;

/// How one CSV file's records hold a table's columns.
pub(crate) struct Layout {
    /// Per column: the record field it reads, or `$file`.
    pub columns: Vec<TextCol<RecordField>>,
    /// The fields of a record.
    pub width: usize,
    /// The header a file with none takes before its first new row.
    pub header: Option<Vec<String>>,
}

/// A group's rows as its view locates them: CSV records (all of the
/// scan's), template lines, or the nodes the rows path selects.
pub(crate) enum Kind<'a> {
    Csv {
        csv: &'a Csv,
        layout: Layout,
    },
    Lines {
        template: &'a Template<usize>,
        columns: &'a [TextCol],
        lines: Vec<Line>,
    },
    Doc {
        doc: &'a Doc,
        rows: &'a [Step],
        columns: &'a [DocCol],
        nodes: Vec<Located<'a>>,
    },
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
    /// Row `r`'s concrete path in its document; a text row has none.
    pub fn segs(&self, r: usize) -> &[Seg] {
        match &self.kind {
            Kind::Doc { nodes, .. } => &nodes[r - self.first].segs,
            Kind::Csv { .. } | Kind::Lines { .. } => &[],
        }
    }

    pub fn rows(&self) -> Range<usize> {
        let len = match &self.kind {
            Kind::Csv { csv, .. } => csv.records.len(),
            Kind::Lines { lines, .. } => lines.len(),
            Kind::Doc { nodes, .. } => nodes.len(),
        };
        self.first..self.first + len
    }

    /// Where row `r` lies, for a message: `file:line`, or a document row's key.
    pub fn place(&self, r: usize, sources: &[Source]) -> String {
        let source = &sources[self.source];
        let i = r - self.first;
        match &self.kind {
            Kind::Csv { csv, .. } => source.at(csv.records[i].span.start),
            Kind::Lines { lines, .. } => source.at(lines[i].span.start),
            Kind::Doc { rows, nodes, .. } => doc_key(&source.path, rows, &nodes[i].segs),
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
        View::Csv { columns } => csv_rows(src, table, columns)?,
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
            let kind = Kind::Lines {
                template,
                columns,
                lines,
            };
            (kind, cells)
        }
        View::Doc {
            syntax,
            rows,
            columns,
        } => doc_rows(src, table, *syntax, rows, columns)?,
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

fn csv_rows<'a>(
    src: &'a Source,
    table: &Table,
    columns: &[TextCol],
) -> Result<(Kind<'a>, Vec<Cells>), CodecError> {
    let csv = src.csv()?;
    let layout = layout(src, csv, table, columns)?;
    let cells = csv
        .records
        .iter()
        .map(|record| {
            layout
                .columns
                .iter()
                .map(|column| match column {
                    TextCol::Field(RecordField(i)) => {
                        let field = &record.fields[*i];
                        (field.quoted || !field.value.is_empty())
                            .then(|| Raw::Text(field.value.clone()))
                    }
                    TextCol::File => file_cell(src),
                })
                .collect()
        })
        .collect();
    Ok((Kind::Csv { csv, layout }, cells))
}

/// The record field each column reads: by name in the header, or, in a
/// file with no header, by its place among the table's fields.
fn layout(
    src: &Source,
    csv: &Csv,
    table: &Table,
    columns: &[TextCol],
) -> Result<Layout, CodecError> {
    let Some(header) = &csv.header else {
        let names: Vec<String> = columns
            .iter()
            .zip(&table.names)
            .filter(|(column, _)| matches!(column, TextCol::Field(_)))
            .map(|(_, name)| name.clone())
            .collect();
        let columns = columns
            .iter()
            .map(|column| match column {
                TextCol::Field(place) => TextCol::Field(RecordField(*place)),
                TextCol::File => TextCol::File,
            })
            .collect();
        return Ok(Layout {
            columns,
            width: names.len(),
            header: Some(names),
        });
    };
    let path = &src.path;
    let columns = columns
        .iter()
        .zip(&table.names)
        .map(|(column, name)| {
            if *column == TextCol::File {
                return Ok(TextCol::File);
            }
            let mut at = header
                .fields
                .iter()
                .enumerate()
                .filter(|(_, f)| f.value == *name);
            match (at.next(), at.next()) {
                (Some((i, _)), None) => Ok(TextCol::Field(RecordField(i))),
                (None, _) => Err(CodecError::malformed(format!(
                    "{path}: the header has no column '{name}' (table '{}')",
                    table.id
                ))),
                (Some(_), Some(_)) => Err(CodecError::malformed(format!(
                    "{path}: the header names column '{name}' twice"
                ))),
            }
        })
        .collect::<Result<_, _>>()?;
    Ok(Layout {
        columns,
        width: header.fields.len(),
        header: None,
    })
}

fn line_cells(src: &Source, line: &Line, columns: &[TextCol]) -> Cells {
    columns
        .iter()
        .map(|column| match column {
            TextCol::Field(hole) => {
                let text = &src.text[line.holes[*hole].clone()];
                (!text.is_empty()).then(|| Raw::Text(text.to_string()))
            }
            TextCol::File => file_cell(src),
        })
        .collect()
}

fn doc_rows<'a>(
    src: &'a Source,
    table: &Table,
    syntax: Syntax,
    rows: &'a [Step],
    columns: &'a [DocCol],
) -> Result<(Kind<'a>, Vec<Cells>), CodecError> {
    let doc = src.doc(syntax)?;
    let path = src.path.as_str();
    let fail = |at: String, detail: String| CodecError::malformed(format!("{at}: {detail}"));
    let nodes =
        select(&doc.node, rows).map_err(|e| fail(format!("{path} (table '{}')", table.id), e))?;
    let mut out = Vec::new();
    for located in &nodes {
        let key = doc_key(path, rows, &located.segs);
        let mut cells = Vec::new();
        for (column, name) in columns.iter().zip(&table.names) {
            cells.push(match column {
                DocCol::Path(segs) => {
                    let at = format!("{key}{}", &spell_segs('@', segs)[1..]);
                    cell(located, segs).map_err(|e| fail(at, format!("column '{name}' {e}")))?
                }
                DocCol::Wild(wild) => Some(bound(&located.segs[wild.step])),
                DocCol::File => file_cell(src),
            });
        }
        out.push(cells);
    }
    let kind = Kind::Doc {
        doc,
        rows,
        columns,
        nodes,
    };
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
