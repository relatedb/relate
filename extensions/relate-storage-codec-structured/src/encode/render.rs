//! The changes rendered as each source's new text: its CSV and line
//! groups as byte splices, its document groups through the YAML and JSON
//! edit kit in the source's own syntax.

use std::collections::HashMap;

use relate_codec_yaml::{Edits, Splices};
use relate_model::folder_codec::CodecError;

use super::doc::{self, DocBatch};
use super::text::{self, TextBatch};
use super::{Batch, Changes, Placed};
use crate::decode::Model;
use crate::mapping::Mapping;
use crate::rows::{Kind, Source};

/// Every source's new text, and where its document rows land.
pub(super) fn render(
    sources: &[Source],
    model: &Model,
    mapping: &Mapping,
    changes: &Changes,
) -> Result<(Vec<String>, Placed), CodecError> {
    let mut appends: HashMap<(usize, usize), Vec<usize>> = HashMap::new();
    for (a, append) in changes.appends.iter().enumerate() {
        appends
            .entry((append.row.table, append.source))
            .or_default()
            .push(a);
    }
    let mut placed = Placed::new();
    let mut texts = Vec::new();
    for (s, source) in sources.iter().enumerate() {
        let mut texts_of = Vec::new();
        let mut docs_of = Vec::new();
        let mut doc = None;
        for group in model.groups.iter().filter(|g| g.source == s) {
            let batch = Batch {
                source,
                table: &mapping.tables[group.table],
                rows: group.rows(),
                changes,
                new: appends
                    .get(&(group.table, s))
                    .map_or(&[][..], Vec::as_slice),
            };
            match &group.kind {
                Kind::Csv { csv, layout } => texts_of.push(TextBatch::Csv { batch, csv, layout }),
                Kind::Lines {
                    template,
                    columns,
                    lines,
                } => texts_of.push(TextBatch::Lines {
                    batch,
                    template,
                    columns,
                    lines,
                }),
                Kind::Doc {
                    doc: parsed,
                    rows,
                    columns,
                    nodes,
                } => {
                    doc = Some(*parsed);
                    docs_of.push(DocBatch {
                        batch,
                        rows,
                        columns,
                        nodes,
                    });
                }
            }
        }
        let mut splices = Splices::new(&source.path, &source.text);
        text::write(&mut splices, &source.text, &texts_of)?;
        let text = match doc {
            None => splices.apply()?,
            Some(doc) => {
                let mut edits = Edits::over(splices, doc.syntax);
                placed.extend(doc::write(&mut edits, &source.path, doc, &docs_of)?);
                edits.apply()?
            }
        };
        texts.push(text);
    }
    Ok((texts, placed))
}
