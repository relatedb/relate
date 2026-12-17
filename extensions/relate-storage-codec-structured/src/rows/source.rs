use std::cell::OnceCell;

use relate_codec_yaml::{Node, Syntax};
use relate_model::folder_codec::{CodecError, FolderFile};

use crate::csv::{self, Csv};
use crate::mapping::Mapping;
use crate::table::View;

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
    syntax: Option<Syntax>,
    csv: OnceCell<Csv>,
    doc: OnceCell<Doc>,
}

impl Source {
    #[cfg(test)]
    pub(super) fn for_test(path: &str, text: &str) -> Self {
        Self {
            file: 0,
            path: path.into(),
            text: text.into(),
            syntax: None,
            csv: OnceCell::new(),
            doc: OnceCell::new(),
        }
    }

    pub(super) fn csv(&self) -> Result<&Csv, CodecError> {
        cached(&self.csv, || csv::scan(&self.path, &self.text))
    }

    /// The document, written back in the syntax resolved for this source.
    pub(super) fn doc(&self) -> Result<&Doc, CodecError> {
        let syntax = self
            .syntax
            .expect("a document table's source carries a document syntax");
        cached(&self.doc, || {
            Ok(Doc {
                syntax,
                node: relate_codec_yaml::parse(&self.path, &self.text)?,
            })
        })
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
        let mut claimed = false;
        let mut syntax = None;
        for table in mapping.tables.iter().filter(|t| t.claims(path)) {
            claimed = true;
            if let View::Doc {
                syntax: table_syntax,
                ..
            } = table.view
            {
                match syntax {
                    None => syntax = Some(table_syntax),
                    Some(held) if held == table_syntax => {}
                    Some(held) => {
                        return Err(CodecError::malformed(format!(
                            "{path}: one table reads it as {} and another as {}",
                            syntax_name(held),
                            syntax_name(table_syntax)
                        )));
                    }
                }
            }
        }
        if !claimed {
            continue;
        }
        let text = String::from_utf8(folder_file.bytes.clone())
            .map_err(|_| CodecError::malformed(format!("{path}: is not UTF-8")))?;
        sources.push(Source {
            file,
            path: path.clone(),
            text,
            syntax,
            csv: OnceCell::new(),
            doc: OnceCell::new(),
        });
    }
    Ok(sources)
}

fn cached<T>(
    cell: &OnceCell<T>,
    parse: impl FnOnce() -> Result<T, CodecError>,
) -> Result<&T, CodecError> {
    if let Some(value) = cell.get() {
        return Ok(value);
    }
    let value = parse()?;
    Ok(cell.get_or_init(|| value))
}

fn syntax_name(syntax: Syntax) -> &'static str {
    match syntax {
        Syntax::Json => "JSON",
        Syntax::Yaml => "YAML",
    }
}
