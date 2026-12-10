//! The folder codec wire (ADR-0834): JSON-RPC 2.0 over stdio, one request
//! per line, the host the client and the codec child the server.
//!
//! Four methods: `initialize` (the protocol handshake, answering the
//! codec's identity and the file extensions it reads), `select` (the
//! walked folder paths to the ones the codec reads, ADR-0863), `decode`
//! (folder files to a keyed graph) and `encode` (the original files plus
//! the checkpoint cut to a [`FolderPatch`]). The exchange types are
//! `relate_model::folder_codec`'s; a codec's refusal rides a JSON-RPC
//! error whose code names its [`CodecErrorKind`]. A codec that answers
//! `wantsOntology` receives the store's [`CodecOntology`] on every
//! `select`, `decode` and `encode`; the member is absent otherwise.
//!
//! Host side: [`CodecRequest::to_line`] writes a call and
//! [`decode_response`] reads its typed answer. Child side: [`serve`] is a
//! codec child's whole `main` over a [`CodecHandler`]. Both directions
//! write every line through one encoder under [`MAX_CODEC_MESSAGE_BYTES`]:
//! a frame that does not encode, or encodes past the cap, is a typed
//! [`OutgoingLineError`], never a panic or an oversized line.

use std::borrow::Cow;
use std::fmt;
use std::io::{BufRead, Write};

use relate_model::folder_codec::{
    CodecError, CodecErrorKind, CodecGraph, CodecOntology, EncodeGraph, FolderFile, FolderPatch,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::mcp::{
    decode_request, Response, ResponseError, RpcError, INTERNAL_ERROR, INVALID_PARAMS,
    INVALID_REQUEST, JSONRPC_VERSION, METHOD_NOT_FOUND,
};
use crate::read_cap::{read_line_capped, write_line, CappedLine};

/// The protocol both sides name in the `initialize` handshake.
pub const CODEC_PROTOCOL: &str = "relate-codec/1";

/// The most bytes one wire line may carry, in either direction.
pub const MAX_CODEC_MESSAGE_BYTES: u64 = 256 * 1024 * 1024;

const CODEC_MALFORMED: i64 = -32001;
const CODEC_UNSUPPORTED: i64 = -32002;

/// The wire's four methods; [`Self::as_str`] is the one table of their
/// names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecMethod {
    Initialize,
    Select,
    Decode,
    Encode,
}

impl CodecMethod {
    pub const ALL: [Self; 4] = [Self::Initialize, Self::Select, Self::Decode, Self::Encode];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Initialize => "initialize",
            Self::Select => "select",
            Self::Decode => "decode",
            Self::Encode => "encode",
        }
    }

    pub(crate) fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|method| method.as_str() == name)
    }
}

/// The `initialize` params: the protocol the host speaks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitializeParams {
    pub protocol: String,
}

/// A codec's identity, the file extensions (without the dot) it reads,
/// and whether it asks for the store's ontology.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct CodecInfo {
    pub name: String,
    pub version: String,
    pub file_extensions: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wants_ontology: bool,
}

/// The `initialize` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitializeResult {
    pub protocol: String,
    pub codec: CodecInfo,
}

impl CodecInfo {
    /// Whether `path`'s file name ends in one of the declared file
    /// extensions — the selection a [`CodecHandler`] keeps by default.
    pub fn has_file_extension(&self, path: &str) -> bool {
        std::path::Path::new(path)
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| self.file_extensions.iter().any(|known| known == extension))
    }
}

impl InitializeResult {
    /// The codec's identity, once its protocol is [`CODEC_PROTOCOL`].
    pub fn into_info(self) -> Result<CodecInfo, CodecWireError> {
        if self.protocol == CODEC_PROTOCOL {
            Ok(self.codec)
        } else {
            Err(CodecWireError::ProtocolMismatch {
                spoke: self.protocol,
            })
        }
    }
}

/// The `select` params: every walked folder path the codec may read, and
/// the store's ontology when the codec asked for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectParams<'a> {
    pub paths: Cow<'a, [String]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ontology: Option<Cow<'a, CodecOntology>>,
}

/// The `select` result: the offered paths the codec reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectResult {
    pub paths: Vec<String>,
}

/// The `decode` params: every folder file the codec reads, and the
/// store's ontology when the codec asked for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecodeParams<'a> {
    pub files: Cow<'a, [FolderFile]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ontology: Option<Cow<'a, CodecOntology>>,
}

/// The `encode` params: the files as last loaded, the checkpoint cut,
/// and the store's ontology when the codec asked for it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EncodeParams<'a> {
    pub files: Cow<'a, [FolderFile]>,
    pub graph: Cow<'a, EncodeGraph>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ontology: Option<Cow<'a, CodecOntology>>,
}

/// One typed codec request: its `params` by method. The JSON-RPC
/// `method` is [`Self::method`]'s name ([`CodecMethod::as_str`]); the
/// variant serializes as its params alone.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum CodecRequest<'a> {
    Initialize(InitializeParams),
    Select(SelectParams<'a>),
    Decode(DecodeParams<'a>),
    Encode(EncodeParams<'a>),
}

#[derive(Serialize)]
struct RequestFrame<'r, 'a> {
    jsonrpc: &'static str,
    id: u64,
    method: &'static str,
    params: &'r CodecRequest<'a>,
}

#[derive(Serialize)]
struct SuccessFrame<'a, R> {
    jsonrpc: &'static str,
    id: &'a Value,
    result: &'a R,
}

impl CodecRequest<'_> {
    /// The `initialize` request this host speaks.
    pub fn initialize() -> Self {
        Self::Initialize(InitializeParams {
            protocol: CODEC_PROTOCOL.to_string(),
        })
    }

    pub fn method(&self) -> CodecMethod {
        match self {
            Self::Initialize(_) => CodecMethod::Initialize,
            Self::Select(_) => CodecMethod::Select,
            Self::Decode(_) => CodecMethod::Decode,
            Self::Encode(_) => CodecMethod::Encode,
        }
    }

    /// This request as one wire line (no terminator) under
    /// [`MAX_CODEC_MESSAGE_BYTES`], serialized without copying the files.
    /// A graph value the wire cannot carry, or a line past the cap, is
    /// an [`OutgoingLineError`].
    pub fn to_line(&self, id: u64) -> Result<String, OutgoingLineError> {
        capped_line(
            &RequestFrame {
                jsonrpc: JSONRPC_VERSION,
                id,
                method: self.method().as_str(),
                params: self,
            },
            MAX_CODEC_MESSAGE_BYTES,
        )
    }
}

/// Why an outgoing wire line could not be written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutgoingLineError {
    /// The frame does not encode as JSON (a value the wire cannot carry).
    Unencodable { detail: String },
    /// The encoded line is past the message cap.
    TooLarge { bytes: u64, cap: u64 },
}

impl fmt::Display for OutgoingLineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unencodable { detail } => write!(f, "the message does not encode: {detail}"),
            Self::TooLarge { bytes, cap } => {
                write!(
                    f,
                    "the message is {bytes} bytes, past the {cap}-byte message cap"
                )
            }
        }
    }
}

impl std::error::Error for OutgoingLineError {}

/// One outgoing wire line under `cap` — the one encoder the host's
/// requests and the child's answers both write through.
fn capped_line<T: Serialize>(frame: &T, cap: u64) -> Result<String, OutgoingLineError> {
    let line = serde_json::to_string(frame).map_err(|e| OutgoingLineError::Unencodable {
        detail: e.to_string(),
    })?;
    let bytes = line.len() as u64;
    if bytes > cap {
        return Err(OutgoingLineError::TooLarge { bytes, cap });
    }
    Ok(line)
}

impl CodecRequest<'static> {
    /// The typed request a JSON-RPC `method` and `params` carry.
    pub(crate) fn from_parts(method: &str, params: Option<Value>) -> Result<Self, RpcError> {
        let Some(method) = CodecMethod::parse(method) else {
            return Err(RpcError {
                code: METHOD_NOT_FOUND,
                message: format!("unknown codec method '{method}'"),
            });
        };
        let invalid = |detail: String| RpcError {
            code: INVALID_PARAMS,
            message: format!("invalid {} params: {detail}", method.as_str()),
        };
        let params = params.ok_or_else(|| invalid("params are required".to_string()))?;
        match method {
            CodecMethod::Initialize => serde_json::from_value(params).map(Self::Initialize),
            CodecMethod::Select => serde_json::from_value(params).map(Self::Select),
            CodecMethod::Decode => serde_json::from_value(params).map(Self::Decode),
            CodecMethod::Encode => serde_json::from_value(params).map(Self::Encode),
        }
        .map_err(|e| invalid(e.to_string()))
    }
}

/// Why the host could not take a codec's answer.
#[derive(Debug, Clone, PartialEq)]
pub enum CodecWireError {
    /// The line is not a JSON-RPC 2.0 response carrying the expected result.
    Malformed { detail: String },
    /// The response answered another id.
    IdMismatch { expected: u64, got: Value },
    /// The codec refused the call.
    Codec(CodecError),
    /// A JSON-RPC error that is not a codec refusal.
    Rpc(RpcError),
    /// The codec speaks another protocol than [`CODEC_PROTOCOL`].
    ProtocolMismatch { spoke: String },
}

impl fmt::Display for CodecWireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed { detail } => write!(f, "malformed codec response: {detail}"),
            Self::IdMismatch { expected, got } => write!(
                f,
                "the codec answered id {got}, but the host sent id {expected}"
            ),
            Self::Codec(error) => write!(f, "the codec refused: {error}"),
            Self::Rpc(error) => write!(
                f,
                "the codec answered error {}: {}",
                error.code, error.message
            ),
            Self::ProtocolMismatch { spoke } => write!(
                f,
                "the codec speaks protocol '{spoke}'; this host speaks '{CODEC_PROTOCOL}'"
            ),
        }
    }
}

impl std::error::Error for CodecWireError {}

fn error_code(kind: CodecErrorKind) -> i64 {
    match kind {
        CodecErrorKind::Malformed => CODEC_MALFORMED,
        CodecErrorKind::Unsupported => CODEC_UNSUPPORTED,
    }
}

fn error_kind(code: i64) -> Option<CodecErrorKind> {
    CodecErrorKind::ALL
        .into_iter()
        .find(|kind| error_code(*kind) == code)
}

/// Decode the codec's answer to request `id` as `T`: [`InitializeResult`],
/// [`SelectResult`], [`CodecGraph`] or [`FolderPatch`].
pub fn decode_response<T: DeserializeOwned>(line: &[u8], id: u64) -> Result<T, CodecWireError> {
    let malformed = |detail: String| CodecWireError::Malformed { detail };
    let response: Response = serde_json::from_slice(line).map_err(|e| malformed(e.to_string()))?;
    if response.id != id {
        return Err(CodecWireError::IdMismatch {
            expected: id,
            got: response.id,
        });
    }
    match response.into_result() {
        Ok(result) => serde_json::from_value(result).map_err(|e| malformed(e.to_string())),
        Err(ResponseError::Shape(detail)) => Err(malformed(detail)),
        Err(ResponseError::Rpc(error)) => Err(match error_kind(error.code) {
            Some(kind) => CodecWireError::Codec(CodecError {
                kind,
                message: error.message,
            }),
            None => CodecWireError::Rpc(error),
        }),
    }
}

/// A codec's operations; [`serve`] answers the wire with them. The
/// ontology is `Some` only when the codec's [`CodecInfo`] asks for it and
/// the store has one.
pub trait CodecHandler {
    /// The offered paths the codec reads, each decided on its path alone
    /// (the host may offer any subset). By default, the paths whose file
    /// extension `info` declares.
    fn select(
        &mut self,
        info: &CodecInfo,
        paths: &[String],
        _ontology: Option<&CodecOntology>,
    ) -> Result<Vec<String>, CodecError> {
        Ok(paths
            .iter()
            .filter(|path| info.has_file_extension(path))
            .cloned()
            .collect())
    }

    fn decode(
        &mut self,
        files: &[FolderFile],
        ontology: Option<&CodecOntology>,
    ) -> Result<CodecGraph, CodecError>;
    fn encode(
        &mut self,
        files: &[FolderFile],
        graph: &EncodeGraph,
        ontology: Option<&CodecOntology>,
    ) -> Result<FolderPatch, CodecError>;
}

/// A codec child's whole `main`: serve stdin until it closes, and on a
/// protocol failure report it on stderr and exit 1.
pub fn serve(info: CodecInfo, mut handler: impl CodecHandler) {
    let outcome = serve_session(
        std::io::stdin().lock(),
        std::io::stdout().lock(),
        &info,
        &mut handler,
        MAX_CODEC_MESSAGE_BYTES,
    );
    if let Err(error) = outcome {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

/// Where a session stands: a codec answers `initialize` once, first,
/// and every other method only after it.
#[derive(Clone, Copy)]
enum SessionState {
    AwaitingInitialize,
    Ready,
}

/// Why a codec session ended before its input closed.
#[derive(Debug)]
pub(crate) enum SessionError {
    /// Reading the host's next request failed.
    Read(std::io::Error),
    /// The host's request is past the message cap.
    TooLarge { cap: u64 },
    /// The request was refused with a JSON-RPC error, written to the host;
    /// the session ends on it.
    Refused { code: i64, message: String },
    /// The codec's result does not encode as JSON.
    Unencodable { detail: String },
    /// Not even the shortest refusal fits the message cap: the session
    /// cannot answer at all.
    Unanswerable { cap: u64 },
    /// Writing a line to the host failed.
    Write {
        what: &'static str,
        source: std::io::Error,
    },
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(error) => write!(f, "reading the host's request failed: {error}"),
            Self::TooLarge { cap } => {
                write!(f, "the host's request exceeds the {cap}-byte message cap")
            }
            Self::Refused { code, message } => write!(f, "{message} (error {code})"),
            Self::Unencodable { detail } => write!(
                f,
                "serializing the codec's result failed: the message does not encode: {detail}"
            ),
            Self::Unanswerable { cap } => write!(
                f,
                "the codec cannot answer within the {cap}-byte message cap"
            ),
            Self::Write { what, source } => {
                write!(f, "writing the codec's {what} failed: {source}")
            }
        }
    }
}

fn serve_session(
    mut input: impl BufRead,
    mut out: impl Write,
    info: &CodecInfo,
    handler: &mut impl CodecHandler,
    cap: u64,
) -> Result<(), SessionError> {
    let mut state = SessionState::AwaitingInitialize;
    loop {
        let line = match read_line_capped(&mut input, cap).map_err(SessionError::Read)? {
            CappedLine::Eof => return Ok(()),
            CappedLine::Exceeded => return Err(SessionError::TooLarge { cap }),
            CappedLine::Line(line) => line,
        };
        let request = match decode_request(line.trim_ascii_end()) {
            Ok(request) => request,
            Err(error) => {
                return refuse(&mut out, cap, Value::Null, error.code(), error.to_string())
            }
        };
        let Some(id) = request.id else {
            return refuse(
                &mut out,
                cap,
                Value::Null,
                INVALID_REQUEST,
                format!("the codec wire has no notifications: '{}'", request.method),
            );
        };
        let request = match CodecRequest::from_parts(&request.method, request.params) {
            Ok(request) => request,
            Err(error) => return refuse(&mut out, cap, id, error.code, error.message),
        };
        match (state, request) {
            (SessionState::AwaitingInitialize, CodecRequest::Initialize(params)) => {
                if params.protocol != CODEC_PROTOCOL {
                    return refuse(
                        &mut out,
                        cap,
                        id,
                        INVALID_PARAMS,
                        format!(
                            "unsupported codec protocol '{}': this codec speaks '{CODEC_PROTOCOL}'",
                            params.protocol
                        ),
                    );
                }
                state = SessionState::Ready;
                let result = InitializeResult {
                    protocol: CODEC_PROTOCOL.to_string(),
                    codec: info.clone(),
                };
                answer(&mut out, &id, Ok(&result), cap)?;
            }
            (SessionState::AwaitingInitialize, request) => {
                let message = format!("'{}' before 'initialize'", request.method().as_str());
                return refuse(&mut out, cap, id, INVALID_REQUEST, message);
            }
            (SessionState::Ready, CodecRequest::Initialize(_)) => {
                let message = "the session is already initialized".to_string();
                return refuse(&mut out, cap, id, INVALID_REQUEST, message);
            }
            (SessionState::Ready, CodecRequest::Select(params)) => {
                let outcome = handler
                    .select(info, &params.paths, params.ontology.as_deref())
                    .map(|paths| SelectResult { paths });
                answer(&mut out, &id, outcome.as_ref(), cap)?;
            }
            (SessionState::Ready, CodecRequest::Decode(params)) => {
                let outcome = handler.decode(&params.files, params.ontology.as_deref());
                answer(&mut out, &id, outcome.as_ref(), cap)?;
            }
            (SessionState::Ready, CodecRequest::Encode(params)) => {
                let outcome =
                    handler.encode(&params.files, &params.graph, params.ontology.as_deref());
                answer(&mut out, &id, outcome.as_ref(), cap)?;
            }
        }
    }
}

fn answer<R: Serialize>(
    out: &mut impl Write,
    id: &Value,
    outcome: Result<&R, &CodecError>,
    cap: u64,
) -> Result<(), SessionError> {
    let frame = |result| SuccessFrame {
        jsonrpc: JSONRPC_VERSION,
        id,
        result,
    };
    // The answer's line, or the error that keeps the session in its
    // place: the codec's refusal, or an answer past the cap — the host's
    // to hear about.
    let answered = match outcome {
        Ok(result) => match capped_line(&frame(result), cap) {
            Ok(line) => Ok(line),
            Err(error @ OutgoingLineError::TooLarge { .. }) => {
                Err((INTERNAL_ERROR, format!("the codec's response: {error}")))
            }
            Err(OutgoingLineError::Unencodable { detail }) => {
                return Err(SessionError::Unencodable { detail })
            }
        },
        Err(error) => Err((error_code(error.kind), error.message.clone())),
    };
    let line = match answered {
        Ok(line) => line,
        Err((code, message)) => error_line(id, code, &message, cap)?,
    };
    write_line(out, &line).map_err(|source| SessionError::Write {
        what: "response",
        source,
    })
}

/// One JSON-RPC error line under `cap`, through the one capped encoder
/// every outgoing line takes. An error whose line would pass the cap keeps
/// its code and carries [`TOO_LARGE_REFUSAL`] instead of its message, so
/// the host still reads a refusal; failing that (an outsized id), the
/// same short refusal answers with no id. A cap that cannot carry even
/// that ends the session.
fn error_line(id: &Value, code: i64, message: &str, cap: u64) -> Result<String, SessionError> {
    [
        Response::error(id.clone(), code, message),
        Response::error(id.clone(), code, TOO_LARGE_REFUSAL),
        Response::error(Value::Null, code, TOO_LARGE_REFUSAL),
    ]
    .iter()
    .find_map(|response| capped_line(response, cap).ok())
    .ok_or(SessionError::Unanswerable { cap })
}

/// The message an error line carries in place of one past the cap.
const TOO_LARGE_REFUSAL: &str = "the codec's error message exceeds the message cap";

/// Answer the request with a JSON-RPC error and end the session on it.
fn refuse(
    out: &mut impl Write,
    cap: u64,
    id: Value,
    code: i64,
    message: String,
) -> Result<(), SessionError> {
    let line = error_line(&id, code, &message, cap)?;
    write_line(out, &line).map_err(|source| SessionError::Write {
        what: "refusal",
        source,
    })?;
    Err(SessionError::Refused { code, message })
}

#[cfg(test)]
mod tests;
