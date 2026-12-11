//! CSV and line rows written back as byte splices: a changed cell replaces
//! its own field or placeholder bytes, a deleted row takes its whole line,
//! a new row is appended after the last line in the file's own line break.
//! Every group of one file appends into one tail, so the file's last line
//! is separated from the new rows once, however many tables add rows.

use relate_codec_yaml::Splices;
use relate_model::folder_codec::CodecError;
use relate_model::CypherValue;

use super::{pin_file, Batch, CellEdit, Cells, RowChange};
use crate::csv::Csv;
use crate::declared;
use crate::lines::{Line, Piece, Template};
use crate::refuse;
use crate::rows::Layout;
use crate::table::{RecordField, TextCol};

/// A CSV or line group, as its view locates its rows.
pub(super) enum TextBatch<'b, 'm> {
    Csv {
        batch: Batch<'b, 'm>,
        csv: &'b Csv,
        layout: &'b Layout,
    },
    Lines {
        batch: Batch<'b, 'm>,
        template: &'b Template<usize>,
        columns: &'b [TextCol],
        lines: &'b [Line],
    },
}

/// What one file's groups add at its end: the new rows, each ended in the
/// file's line break, and whether a deleted row already cut the file back
/// to the end of a line.
#[derive(Default)]
struct Tail {
    cut_to_end: bool,
    lines: String,
}

/// Every group of one source written into `edits`.
pub(super) fn write(
    edits: &mut Splices,
    text: &str,
    batches: &[TextBatch],
) -> Result<(), CodecError> {
    let brk = line_break(text);
    let mut tail = Tail::default();
    for batch in batches {
        match batch {
            TextBatch::Csv { batch, csv, layout } => {
                self::csv(edits, &mut tail, brk, batch, csv, layout)?
            }
            TextBatch::Lines {
                batch,
                template,
                columns,
                lines,
            } => self::lines(edits, &mut tail, brk, batch, template, columns, lines)?,
        }
    }
    append(edits, text, brk, tail);
    Ok(())
}

/// Every edited field of a kept row: a field and its edit, or a refusal
/// for an edit to `$file`.
fn fields<'c, 'm, F: Copy>(
    batch: &Batch,
    cells: &'c Cells<'m>,
    columns: &[TextCol<F>],
    at: &str,
) -> Result<Vec<(F, &'c CellEdit<'m>)>, CodecError> {
    let mut out = Vec::new();
    for (c, (edit, column)) in cells.iter().zip(columns).enumerate() {
        match (edit, column) {
            (CellEdit::Keep, _) => {}
            (edit, TextCol::Field(f)) => out.push((*f, edit)),
            (edit, TextCol::File) => pin_file(edit, &batch.source.path, || {
                format!("{at} column '{}'", batch.table.names[c])
            })?,
        }
    }
    Ok(out)
}

fn csv(
    edits: &mut Splices,
    tail: &mut Tail,
    brk: &str,
    batch: &Batch,
    csv: &Csv,
    layout: &Layout,
) -> Result<(), CodecError> {
    let source = batch.source;
    let text = source.text.as_str();
    for (i, r) in batch.rows.clone().enumerate() {
        let record = &csv.records[i];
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
    if batch.new.is_empty() {
        return Ok(());
    }
    let out = &mut tail.lines;
    if let Some(names) = &layout.header {
        let names: Vec<String> = names
            .iter()
            .map(|name| csv_field(Some(&CypherValue::Str(name.clone())), false, &source.path))
            .collect::<Result<_, _>>()?;
        out.push_str(&names.join(","));
        out.push_str(brk);
    }
    for &a in batch.new {
        let mut line = vec![String::new(); layout.width];
        for (edit, column) in batch.changes.appends[a]
            .row
            .cells
            .iter()
            .zip(&layout.columns)
        {
            if let TextCol::Field(RecordField(f)) = column {
                line[*f] = csv_field(edit.value(), false, &source.path)?;
            }
        }
        out.push_str(&line.join(","));
        out.push_str(brk);
    }
    Ok(())
}

fn lines(
    edits: &mut Splices,
    tail: &mut Tail,
    brk: &str,
    batch: &Batch,
    template: &Template<usize>,
    columns: &[TextCol],
    lines: &[Line],
) -> Result<(), CodecError> {
    let source = batch.source;
    let text = source.text.as_str();
    for (line, r) in lines.iter().zip(batch.rows.clone()) {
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
        for (hole, edit) in fields(batch, cells, columns, &at)? {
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
        out.push_str(brk);
    }
    Ok(())
}

fn csv_field(value: Option<&CypherValue>, quoted: bool, at: &str) -> Result<String, CodecError> {
    let Some(value) = value else {
        return Ok(String::new());
    };
    let text = declared::text(value).map_err(|e| refuse(format!("{at}: {e}")))?;
    let quote = quoted || text.is_empty() || text.contains([',', '"', '\r', '\n']);
    Ok(if quote {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text
    })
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
fn append(edits: &mut Splices, text: &str, brk: &str, tail: Tail) {
    if tail.lines.is_empty() {
        return;
    }
    let bare = text.trim_start_matches('\u{feff}').is_empty();
    let sep = if bare || text.ends_with('\n') || tail.cut_to_end {
        ""
    } else {
        brk
    };
    edits.splice(text.len()..text.len(), format!("{sep}{}", tail.lines));
}
