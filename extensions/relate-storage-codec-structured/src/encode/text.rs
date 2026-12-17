//! CSV and line rows written back as byte splices: a changed cell replaces
//! its own field or placeholder bytes, a deleted row takes its whole line,
//! a new row is appended after the last line in the file's own line break.
//! Every group of one file appends into one tail, so the file's last line
//! is separated from the new rows once, however many tables add rows.

use relate_codec_yaml::Splices;
use relate_model::folder_codec::CodecError;
use relate_model::CypherValue;

use super::{pin_file, Batch, CellEdit, Cells, RowChange};
use crate::declared;
use crate::lines::{Line, Piece, Template};
use crate::refuse;
use crate::rows::{Layout, TextKind};
use crate::table::{Column, Hole, RecordField, TextCol};

type TextBatch<'b, 'm> = Batch<'b, 'm, &'b TextKind<'b>>;

/// What one file's groups add at its end: the new rows, each ended in the
/// file's line break, the optional header for an empty CSV file, and
/// whether a deleted row already cut the file back to the end of a line.
struct Tail {
    brk: &'static str,
    cut_to_end: bool,
    header: Option<Vec<String>>,
    lines: String,
}

impl Tail {
    fn new(brk: &'static str) -> Self {
        Self {
            brk,
            cut_to_end: false,
            header: None,
            lines: String::new(),
        }
    }

    fn set_header(&mut self, path: &str, names: &[String]) -> Result<(), CodecError> {
        match &self.header {
            None => {
                self.header = Some(names.to_vec());
                Ok(())
            }
            Some(held) if held.as_slice() == names => Ok(()),
            Some(_) => Err(refuse(format!(
                "{path}: two CSV tables append different headers to an empty file"
            ))),
        }
    }
}

/// Every group of one source written into `edits`.
pub(super) fn write(
    edits: &mut Splices,
    text: &str,
    batches: &[TextBatch],
) -> Result<(), CodecError> {
    let mut tail = Tail::new(line_break(text));
    for batch in batches {
        match batch.kind {
            TextKind::Csv { layout } => self::csv(edits, &mut tail, batch, layout)?,
            TextKind::Lines {
                template,
                columns,
                lines,
            } => self::lines(edits, &mut tail, batch, template, columns, lines)?,
        }
    }
    append(edits, text, tail);
    Ok(())
}

/// Every edited field of a kept row: a field and its edit, or a refusal
/// for an edit to `$file`.
fn fields<'c, 'm, F: Copy>(
    batch: &TextBatch,
    cells: &'c Cells<'m>,
    columns: &[Column<TextCol<F>>],
    at: &str,
) -> Result<Vec<(F, &'c CellEdit<'m>)>, CodecError> {
    let mut out = Vec::new();
    for (edit, column) in cells.iter().zip(columns) {
        match (edit, column.binding) {
            (CellEdit::Keep, _) => {}
            (edit, TextCol::Field(f)) => out.push((f, edit)),
            (edit, TextCol::File) => pin_file(edit, &batch.source.path, || {
                format!("{at} column '{}'", column.name)
            })?,
        }
    }
    Ok(out)
}

fn csv(
    edits: &mut Splices,
    tail: &mut Tail,
    batch: &TextBatch,
    layout: &Layout,
) -> Result<(), CodecError> {
    edit_csv_rows(edits, tail, batch, layout)?;
    append_csv_rows(tail, batch, layout)
}

fn edit_csv_rows(
    edits: &mut Splices,
    tail: &mut Tail,
    batch: &TextBatch,
    layout: &Layout,
) -> Result<(), CodecError> {
    let source = batch.source;
    let text = source.text.as_str();
    for (r, record) in batch.at_rows(layout.records()) {
        let cells = match &batch.changes.rows[r] {
            RowChange::Keep => continue,
            RowChange::Delete => {
                edits.splice(record.span.start..record.next, String::new());
                tail.cut_to_end |= record.next == text.len();
                continue;
            }
            RowChange::Write(cells) => cells,
        };
        let at = source.at(record.span.start);
        for (RecordField(f), edit) in fields(batch, cells, &layout.columns, &at)? {
            let field = &record.fields[f];
            edits.splice(
                field.span.clone(),
                csv_field(edit.value(), field.quoted, &at)?,
            );
        }
    }
    Ok(())
}

fn append_csv_rows(tail: &mut Tail, batch: &TextBatch, layout: &Layout) -> Result<(), CodecError> {
    if batch.new.is_empty() {
        return Ok(());
    }
    let path = &batch.source.path;
    if let Some(header) = layout.pending_header() {
        tail.set_header(path, header)?;
    }
    let width = layout.width();
    for &a in batch.new {
        let mut line = vec![String::new(); width];
        for (edit, column) in batch.changes.appends[a]
            .row
            .cells
            .iter()
            .zip(&layout.columns)
        {
            if let TextCol::Field(RecordField(f)) = column.binding {
                line[f] = csv_field(edit.value(), false, path)?;
            }
        }
        tail.lines.push_str(&line.join(","));
        tail.lines.push_str(tail.brk);
    }
    Ok(())
}

fn lines(
    edits: &mut Splices,
    tail: &mut Tail,
    batch: &TextBatch,
    template: &Template<usize>,
    columns: &[Column<TextCol<Hole>>],
    lines: &[Line],
) -> Result<(), CodecError> {
    let source = batch.source;
    let text = source.text.as_str();
    for (r, line) in batch.at_rows(lines) {
        let cells = match &batch.changes.rows[r] {
            RowChange::Keep => continue,
            RowChange::Delete => {
                let end = text[line.span.end..]
                    .find('\n')
                    .map_or(text.len(), |i| line.span.end + i + 1);
                edits.splice(line.span.start..end, String::new());
                tail.cut_to_end |= end == text.len();
                continue;
            }
            RowChange::Write(cells) => cells,
        };
        let at = source.at(line.span.start);
        for (Hole(hole), edit) in fields(batch, cells, columns, &at)? {
            edits.splice(line.holes[hole].clone(), line_cell(edit.value(), &at)?);
        }
    }
    let out = &mut tail.lines;
    for &a in batch.new {
        let cells = &batch.changes.appends[a].row.cells;
        for piece in template {
            match piece {
                Piece::Text(literal) => out.push_str(literal),
                Piece::Hole(c) => out.push_str(&line_cell(cells[*c].value(), &source.path)?),
            }
        }
        out.push_str(tail.brk);
    }
    Ok(())
}

fn csv_text(text: &str, quoted: bool) -> String {
    let quote = quoted || text.is_empty() || text.contains([',', '"', '\r', '\n']);
    if quote {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_string()
    }
}

fn csv_field(value: Option<&CypherValue>, quoted: bool, at: &str) -> Result<String, CodecError> {
    let Some(value) = value else {
        return Ok(String::new());
    };
    let text = declared::text(value).map_err(|e| refuse(format!("{at}: {e}")))?;
    Ok(csv_text(&text, quoted))
}

fn line_cell(value: Option<&CypherValue>, at: &str) -> Result<String, CodecError> {
    let Some(value) = value else {
        return Ok(String::new());
    };
    let text = declared::text(value).map_err(|e| refuse(format!("{at}: {e}")))?;
    if text.contains(['\r', '\n']) {
        return Err(refuse(format!(
            "{at}: a line cell cannot hold a line break"
        )));
    }
    Ok(text)
}

/// The line break the file's first line ends in; `\n` when none does.
fn line_break(text: &str) -> &'static str {
    match text.find('\n') {
        Some(i) if text[..i].ends_with('\r') => "\r\n",
        _ => "\n",
    }
}

/// The file's new rows after its last line: a line break first only when
/// the file does not already end in one.
fn append(edits: &mut Splices, text: &str, tail: Tail) {
    if tail.lines.is_empty() {
        return;
    }
    let bare = text.trim_start_matches('\u{feff}').is_empty();
    let sep = if bare || text.ends_with('\n') || tail.cut_to_end {
        ""
    } else {
        tail.brk
    };
    let header = match tail.header {
        Some(names) => {
            let row: Vec<String> = names.iter().map(|name| csv_text(name, false)).collect();
            format!("{}{}", row.join(","), tail.brk)
        }
        None => String::new(),
    };
    edits.splice(
        text.len()..text.len(),
        format!("{sep}{header}{}", tail.lines),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_header_accepts_matching_headers_and_refuses_mismatch() {
        let mut tail = Tail::new("\n");
        let a = vec!["id".to_string(), "name".to_string()];
        let b = vec!["id".to_string(), "title".to_string()];
        assert!(tail.set_header("a.csv", &a).is_ok());
        assert!(tail.set_header("a.csv", &a).is_ok());
        assert_eq!(tail.header.as_deref(), Some(a.as_slice()));
        let err = tail.set_header("a.csv", &b).unwrap_err();
        assert!(err.message.contains("different headers"), "{err}");
    }
}
