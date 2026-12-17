//! The changes rendered as each source's new text: its CSV and line
//! groups as byte splices, its document groups through the YAML and JSON
//! edit kit in the source's own syntax.

use relate_codec_yaml::{Edits, Splices};
use relate_model::folder_codec::CodecError;

use super::doc;
use super::text;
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
    let mut placed = Placed::new();
    let mut texts = Vec::new();
    for (s, source) in sources.iter().enumerate() {
        let mut texts_of = Vec::new();
        let mut docs_of = Vec::new();
        for (g, group) in model
            .groups
            .iter()
            .enumerate()
            .filter(|(_, group)| group.source == s)
        {
            let table = &mapping.tables[group.table];
            let new = changes.by_group[g].as_slice();
            match &group.kind {
                Kind::Text(kind) => texts_of.push(Batch {
                    source,
                    table,
                    first: group.first,
                    changes,
                    new,
                    kind,
                }),
                Kind::Doc(kind) => docs_of.push(Batch {
                    source,
                    table,
                    first: group.first,
                    changes,
                    new,
                    kind,
                }),
            }
        }
        let mut splices = Splices::new(&source.path, &source.text);
        text::write(&mut splices, &source.text, &texts_of)?;
        let text = match docs_of.first().map(|batch| batch.kind.doc) {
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
