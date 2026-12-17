use relate_model::folder_codec::CodecError;

use super::{file_cell, Cells, Kind, Source, TextKind};
use crate::csv::{Csv, Record};
use crate::declared::Raw;
use crate::table::{Column, RecordField, Table, TextCol};

enum CsvState<'a> {
    Empty { header: Vec<String> },
    Table { records: &'a [Record], width: usize },
}

/// How one CSV file's records hold a table's columns.
pub(crate) struct Layout<'a> {
    pub columns: Vec<Column<TextCol<RecordField>>>,
    state: CsvState<'a>,
}

impl<'a> Layout<'a> {
    pub fn records(&self) -> &'a [Record] {
        match &self.state {
            CsvState::Empty { .. } => &[],
            CsvState::Table { records, .. } => records,
        }
    }

    pub fn width(&self) -> usize {
        match &self.state {
            CsvState::Empty { header } => header.len(),
            CsvState::Table { width, .. } => *width,
        }
    }

    pub fn pending_header(&self) -> Option<&[String]> {
        match &self.state {
            CsvState::Empty { header } => Some(header),
            CsvState::Table { .. } => None,
        }
    }
}

pub(super) fn csv_rows<'a>(
    src: &'a Source,
    table: &Table,
    columns: &[Column<TextCol>],
) -> Result<(Kind<'a>, Vec<Cells>), CodecError> {
    let layout = layout(src, src.csv()?, table, columns)?;
    let cells = layout
        .records()
        .iter()
        .map(|record| {
            layout
                .columns
                .iter()
                .map(|column| match column.binding {
                    TextCol::Field(RecordField(i)) => {
                        let field = &record.fields[i];
                        (field.quoted || !field.value.is_empty())
                            .then(|| Raw::Text(field.value.clone()))
                    }
                    TextCol::File => file_cell(src),
                })
                .collect()
        })
        .collect();
    Ok((Kind::Text(TextKind::Csv { layout }), cells))
}

/// The record field each column reads: by name in the header, or, in a
/// file with no header, by its place among the table's fields.
fn layout<'a>(
    src: &Source,
    csv: &'a Csv,
    table: &Table,
    columns: &[Column<TextCol>],
) -> Result<Layout<'a>, CodecError> {
    let existing = match csv {
        Csv::Empty => None,
        Csv::Table { header, records } => Some((header.fields.as_slice(), records.as_slice())),
    };
    let mut pending = Vec::new();
    let mut resolved = Vec::with_capacity(columns.len());
    for column in columns {
        let binding = match column.binding {
            TextCol::File => TextCol::File,
            TextCol::Field(place) => match existing {
                None => {
                    pending.push(column.name.clone());
                    TextCol::Field(RecordField(place))
                }
                Some((fields, _)) => {
                    let mut at = fields
                        .iter()
                        .enumerate()
                        .filter(|(_, f)| f.value == column.name);
                    match (at.next(), at.next()) {
                        (Some((i, _)), None) => TextCol::Field(RecordField(i)),
                        (None, _) => {
                            return Err(CodecError::malformed(format!(
                                "{}: the header has no column '{}' (table '{}')",
                                src.path, column.name, table.id
                            )));
                        }
                        (Some(_), Some(_)) => {
                            return Err(CodecError::malformed(format!(
                                "{}: the header names column '{}' twice",
                                src.path, column.name
                            )));
                        }
                    }
                }
            },
        };
        resolved.push(Column {
            name: column.name.clone(),
            binding,
        });
    }
    let state = match existing {
        None => CsvState::Empty { header: pending },
        Some((fields, records)) => CsvState::Table {
            records,
            width: fields.len(),
        },
    };
    Ok(Layout {
        columns: resolved,
        state,
    })
}

#[cfg(test)]
mod tests {
    use relate_core::glob::PathGlob;

    use super::*;
    use crate::table::View;

    fn csv_table(columns: Vec<Column<TextCol>>) -> Table {
        Table {
            id: "items".into(),
            files: PathGlob::compile("*.csv"),
            view: View::Csv { columns },
        }
    }

    #[test]
    fn layout_builds_empty_and_table_states_and_rejects_bad_headers() {
        let cols = vec![
            Column {
                name: "id".into(),
                binding: TextCol::Field(0),
            },
            Column {
                name: "file".into(),
                binding: TextCol::File,
            },
            Column {
                name: "name".into(),
                binding: TextCol::Field(1),
            },
        ];
        let table = csv_table(cols.clone());

        let empty_src = Source::for_test("a.csv", "");
        let empty_csv = empty_src.csv().unwrap();
        let empty_layout = layout(&empty_src, empty_csv, &table, &cols).unwrap();
        let empty_bindings: Vec<_> = empty_layout.columns.iter().map(|c| c.binding).collect();
        assert_eq!(
            empty_bindings,
            vec![
                TextCol::Field(RecordField(0)),
                TextCol::File,
                TextCol::Field(RecordField(1)),
            ]
        );
        assert!(empty_layout.records().is_empty());
        assert_eq!(empty_layout.width(), 2);
        assert_eq!(
            empty_layout.pending_header(),
            Some(&["id".to_string(), "name".to_string()][..])
        );

        let table_src = Source::for_test("b.csv", "name,extra,id\nAda,x,1\n");
        let table_csv = table_src.csv().unwrap();
        let table_layout = layout(&table_src, table_csv, &table, &cols).unwrap();
        assert_eq!(table_layout.records().len(), 1);
        assert_eq!(table_layout.width(), 3);
        assert!(table_layout.pending_header().is_none());
        let table_bindings: Vec<_> = table_layout.columns.iter().map(|c| c.binding).collect();
        assert_eq!(
            table_bindings,
            vec![
                TextCol::Field(RecordField(2)),
                TextCol::File,
                TextCol::Field(RecordField(0)),
            ]
        );

        let missing_src = Source::for_test("c.csv", "id\n1\n");
        let missing_csv = missing_src.csv().unwrap();
        let err = layout(&missing_src, missing_csv, &table, &cols)
            .err()
            .unwrap();
        assert!(err.message.contains("has no column 'name'"), "{err}");

        let dup_src = Source::for_test("d.csv", "id,name,name\n1,a,b\n");
        let dup_csv = dup_src.csv().unwrap();
        let err = layout(&dup_src, dup_csv, &table, &cols).err().unwrap();
        assert!(err.message.contains("names column 'name' twice"), "{err}");
    }
}
