//! The `structured` folder codec (ADR-0863): CSV, line, JSON and YAML
//! files as a graph, through the store ontology's own
//! `extensions.data_source_tables` and `extensions.data_source_mappings`.
//! Every table is a view over the files its glob selects; node mappings
//! key its rows, relationship mappings join them. Every commit is checked
//! against the files it touches before it lands (ADR-0837 §1).

mod check;
mod csv;
mod declared;
mod decode;
mod encode;
mod keys;
mod lines;
mod mapping;
mod path;
mod rows;
mod table;

use std::sync::LazyLock;

use relate_model::folder_codec::{
    CheckAnswer, CodecError, CodecInfo, CodecOntology, CodecSettings, CodecState, DecodeInput,
    Decoded, EncodeInput, Encoded, FolderCodec, FolderCodecError, FolderFile, GraphDelta,
    RefusalPoint,
};

use crate::decode::{Model, Scope};
use crate::mapping::Mapping;
use crate::rows::sources;
use crate::table::EXTENSIONS;

pub(crate) const NAME: &str = "storage-codec-structured";
/// The package version the committed manifest names — the `initialize`
/// answer a host checks it against (ADR-0834 §5).
pub(crate) const VERSION: &str = "0.1.0";

/// What the codec declares: it reads the store's ontology, refuses at
/// commit, and has the walk offer hidden files — `.env` is one of its
/// line formats (ADR-0863, ADR-0896 §7).
static INFO: LazyLock<CodecInfo> = LazyLock::new(|| CodecInfo {
    file_extensions: EXTENSIONS.iter().map(|(ext, _)| ext.to_string()).collect(),
    wants_ontology: true,
    refusal_point: RefusalPoint::Commit,
    walks_hidden_files: true,
    ..CodecInfo::new(NAME, VERSION)
});

/// A graph change the files cannot hold: the codec's one unsupported refusal.
pub(crate) fn refuse(detail: impl std::fmt::Display) -> CodecError {
    CodecError::unsupported(detail.to_string())
}

pub fn info() -> &'static CodecInfo {
    &INFO
}

/// The `structured` codec. It keeps no codec state: every answer carries
/// an empty one, and the recorded one goes unread.
#[derive(Debug)]
pub struct StructuredCodec;

impl StructuredCodec {
    /// The codec the `initialize` handshake builds: its mapping lives in
    /// the store's ontology, so any settings it is handed refuse the
    /// handshake.
    pub fn open(settings: &CodecSettings) -> Result<Self, FolderCodecError> {
        match settings.0.keys().next() {
            Some(name) => Err(CodecError::malformed(format!(
                "the structured codec takes no settings, not '{name}'"
            ))
            .into()),
            None => Ok(Self),
        }
    }
}

impl FolderCodec for StructuredCodec {
    fn info(&self) -> &CodecInfo {
        info()
    }

    fn select(
        &self,
        paths: &[String],
        ontology: Option<&CodecOntology>,
    ) -> Result<Vec<String>, FolderCodecError> {
        let mapping = Mapping::compile(ontology)?;
        Ok(paths
            .iter()
            .filter(|path| mapping.claims(path))
            .cloned()
            .collect())
    }

    /// No state is read, and its values carry no engine tagging, so the
    /// value-encoding marker goes unread too.
    fn decode(&self, input: DecodeInput<'_>) -> Result<Decoded, FolderCodecError> {
        let mapping = Mapping::compile(input.ontology)?;
        let sources = sources(input.files, &mapping)?;
        Ok(Decoded {
            graph: Model::decode(&sources, &mapping, Scope::Folder)?.graph(&mapping),
            state: CodecState::default(),
        })
    }

    /// No state, as [`Self::decode`]; no vector-indexed property is
    /// written any differently.
    fn encode(&self, input: EncodeInput<'_>) -> Result<Encoded, FolderCodecError> {
        let mapping = Mapping::compile(input.ontology)?;
        Ok(Encoded {
            patch: encode::encode(input.files, input.graph, &mapping, Scope::Folder)?,
            state: CodecState::default(),
        })
    }

    fn check(
        &self,
        paths: &[String],
        files: &[FolderFile],
        delta: &GraphDelta,
        ontology: Option<&CodecOntology>,
    ) -> Result<CheckAnswer, FolderCodecError> {
        Ok(check::check(
            paths,
            files,
            delta,
            &Mapping::compile(ontology)?,
        )?)
    }
}

#[cfg(test)]
mod tests;
