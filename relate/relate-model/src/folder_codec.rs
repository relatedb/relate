//! The folder codec exchange types (ADR-0834): the files a codec reads,
//! the keyed graph it decodes them into, the id-carrying graph the host
//! hands back at checkpoint, and the patch the codec answers with.
//!
//! Engine-free on purpose: the storage seam, the CLI bridge and the codec
//! children all speak these types, and a codec child links no engine.

use std::fmt;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::CypherValue;

/// One file of the folder: its `/`-separated folder-relative path and its
/// exact bytes (base64 on the wire).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderFile {
    pub path: String,
    #[serde(with = "base64_bytes")]
    pub bytes: Vec<u8>,
}

/// A decoded node, identified by the codec's stable key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodecNode {
    pub key: String,
    pub labels: Vec<String>,
    pub props: IndexMap<String, CypherValue>,
}

/// A decoded relationship between two node keys.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodecRel {
    #[serde(rename = "type")]
    pub rel_type: String,
    pub start: String,
    pub end: String,
    pub props: IndexMap<String, CypherValue>,
}

/// The graph a folder decodes into.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodecGraph {
    pub nodes: Vec<CodecNode>,
    pub rels: Vec<CodecRel>,
}

/// A node of the checkpoint cut: its engine id and, when it came from the
/// folder, its codec key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EncodeNode {
    pub id: i64,
    pub key: Option<String>,
    pub labels: Vec<String>,
    pub props: IndexMap<String, CypherValue>,
}

/// A relationship of the checkpoint cut, between two node ids.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EncodeRel {
    pub id: i64,
    #[serde(rename = "type")]
    pub rel_type: String,
    pub start: i64,
    pub end: i64,
    pub props: IndexMap<String, CypherValue>,
}

/// The whole graph the host asks a codec to encode.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EncodeGraph {
    pub nodes: Vec<EncodeNode>,
    pub rels: Vec<EncodeRel>,
}

/// The key a node carries once the patch lands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeKey {
    pub id: i64,
    pub key: String,
}

/// A codec's answer to an encode: the full new bytes of every file to
/// write, the paths to delete, and the key of every node that had none or
/// whose key changed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderPatch {
    pub writes: Vec<FolderFile>,
    pub deletes: Vec<String>,
    pub keys: Vec<NodeKey>,
}

/// The store's committed ontology document in its canonical JSON form,
/// resolved and validated by the host and handed only to a codec that
/// asks for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CodecOntology(pub serde_json::Value);

/// Why a codec refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CodecErrorKind {
    /// A folder file the codec cannot read.
    Malformed,
    /// A graph state the codec cannot express in its files.
    Unsupported,
}

impl CodecErrorKind {
    pub const ALL: [Self; 2] = [Self::Malformed, Self::Unsupported];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Malformed => "malformed",
            Self::Unsupported => "unsupported",
        }
    }
}

/// A codec's refusal; the host fails closed on every one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodecError {
    pub kind: CodecErrorKind,
    pub message: String,
}

impl CodecError {
    pub fn malformed(message: impl Into<String>) -> Self {
        Self {
            kind: CodecErrorKind::Malformed,
            message: message.into(),
        }
    }

    pub fn unsupported(message: impl Into<String>) -> Self {
        Self {
            kind: CodecErrorKind::Unsupported,
            message: message.into(),
        }
    }
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind.as_str(), self.message)
    }
}

impl std::error::Error for CodecError {}

/// Why a folder codec call failed: the codec refused (a typed
/// [`CodecError`], its kind kept), or the call never reached a codec
/// answer — the transport to a codec process failed, timed out, or
/// carried an answer outside the protocol. The host fails closed on
/// both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FolderCodecError {
    Codec(CodecError),
    Transport(String),
}

impl fmt::Display for FolderCodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Codec(error) => error.fmt(f),
            Self::Transport(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for FolderCodecError {}

impl From<CodecError> for FolderCodecError {
    fn from(error: CodecError) -> Self {
        Self::Codec(error)
    }
}

mod base64_bytes {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        STANDARD.decode(text).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::de::DeserializeOwned;
    use serde_json::json;

    fn round_trip<T: Serialize + DeserializeOwned + PartialEq + fmt::Debug>(value: &T) {
        let json = serde_json::to_string(value).unwrap();
        assert_eq!(&serde_json::from_str::<T>(&json).unwrap(), value, "{json}");
    }

    fn props() -> IndexMap<String, CypherValue> {
        IndexMap::from([
            ("name".to_string(), CypherValue::Str("build".into())),
            ("n".to_string(), CypherValue::Int(3)),
            ("ratio".to_string(), CypherValue::Float(1.0)),
            (
                "tags".to_string(),
                CypherValue::List(vec![CypherValue::Str("a".into()), CypherValue::Bool(true)]),
            ),
        ])
    }

    #[test]
    fn folder_file_bytes_are_base64_and_lossless() {
        let file = FolderFile {
            path: "dir/a.txt".into(),
            bytes: vec![0, 159, 146, 150, b'\n', 255],
        };
        assert_eq!(
            serde_json::to_value(&file).unwrap(),
            json!({"path": "dir/a.txt", "bytes": "AJ+Slgr/"})
        );
        round_trip(&file);
        let refused = serde_json::from_value::<FolderFile>(json!({"path": "a", "bytes": "!!"}));
        assert!(refused.is_err());
    }

    #[test]
    fn decoded_graph_round_trips_with_typed_props() {
        let graph = CodecGraph {
            nodes: vec![CodecNode {
                key: "docker-compose.yml#services.web".into(),
                labels: vec!["Service".into()],
                props: props(),
            }],
            rels: vec![CodecRel {
                rel_type: "DEPENDS_ON".into(),
                start: "docker-compose.yml#services.web".into(),
                end: "docker-compose.yml#services.db".into(),
                props: IndexMap::new(),
            }],
        };
        let json = serde_json::to_value(&graph).unwrap();
        assert_eq!(json["rels"][0]["type"], json!("DEPENDS_ON"));
        assert_eq!(json["nodes"][0]["props"]["ratio"], json!(1.0));
        round_trip(&graph);
        let back: CodecGraph = serde_json::from_value(json).unwrap();
        assert!(matches!(
            back.nodes[0].props["ratio"],
            CypherValue::Float(_)
        ));
    }

    #[test]
    fn encode_graph_round_trips_keyed_and_keyless_nodes() {
        let graph = EncodeGraph {
            nodes: vec![
                EncodeNode {
                    id: 0,
                    key: Some("a.txt".into()),
                    labels: vec!["File".into()],
                    props: props(),
                },
                EncodeNode {
                    id: 7,
                    key: None,
                    labels: vec!["Line".into()],
                    props: IndexMap::new(),
                },
            ],
            rels: vec![EncodeRel {
                id: 2,
                rel_type: "HAS_LINE".into(),
                start: 0,
                end: 7,
                props: IndexMap::new(),
            }],
        };
        assert_eq!(
            serde_json::to_value(&graph).unwrap()["nodes"][1]["key"],
            json!(null)
        );
        round_trip(&graph);
    }

    #[test]
    fn folder_patch_and_codec_error_round_trip() {
        round_trip(&FolderPatch {
            writes: vec![FolderFile {
                path: "a.txt".into(),
                bytes: b"alpha\n".to_vec(),
            }],
            deletes: vec!["b.txt".into()],
            keys: vec![NodeKey {
                id: 7,
                key: "a.txt#2".into(),
            }],
        });
        let error = CodecError::unsupported("a.txt: a line cannot carry two labels");
        assert_eq!(
            serde_json::to_value(&error).unwrap(),
            json!({"kind": "unsupported", "message": "a.txt: a line cannot carry two labels"})
        );
        assert_eq!(
            error.to_string(),
            "unsupported: a.txt: a line cannot carry two labels"
        );
        round_trip(&error);
        round_trip(&CodecError::malformed("x"));
    }

    #[test]
    fn a_folder_codec_error_keeps_the_refusal_kind() {
        let refusal = FolderCodecError::from(CodecError::malformed("a.txt: line 3"));
        assert_eq!(
            refusal,
            FolderCodecError::Codec(CodecError::malformed("a.txt: line 3"))
        );
        assert_eq!(refusal.to_string(), "malformed: a.txt: line 3");
        let transport = FolderCodecError::Transport("the codec ended".into());
        assert_eq!(transport.to_string(), "the codec ended");
    }

    #[test]
    fn codec_ontology_is_the_document_json_verbatim() {
        let document = json!({
            "schema": "https://neo4j.com/docs/ontology-graph-spec/1.1.0/schema.json",
            "nodes": {"svc": {"extensions": {"custom": {"acme": {"opaque": ["a", 1]}}}}}
        });
        let ontology = CodecOntology(document.clone());
        assert_eq!(serde_json::to_value(&ontology).unwrap(), document);
        round_trip(&ontology);
    }

    #[test]
    fn unknown_fields_are_refused() {
        let refused = serde_json::from_value::<CodecNode>(
            json!({"key": "k", "labels": [], "props": {}, "extra": 1}),
        );
        assert!(refused.is_err());
        let refused = serde_json::from_value::<CodecErrorKind>(json!("fatal"));
        assert!(refused.is_err());
    }
}
