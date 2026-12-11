//! The child side of the wire: a codec [`Session`] answering one request
//! line at a time, and [`serve`], a codec child's whole `main` over it.

use std::fmt;
use std::io::{BufRead, Write};

use relate_model::folder_codec::{CodecError, CodecSettings, FolderCodec, FolderCodecError};
use serde::Serialize;
use serde_json::value::RawValue;
use serde_json::Value;

use super::{
    capped_line, error_code, CodecRequest, DecodeResult, EncodeResult, ImplicitKeysResult,
    InitializeResult, LegacyRelIdentitiesResult, OutgoingLineError, SelectResult, CODEC_PROTOCOL,
    MAX_CODEC_MESSAGE_BYTES,
};
use crate::jsonrpc::{
    decode_request_as, Response, INTERNAL_ERROR, INVALID_PARAMS, INVALID_REQUEST, JSONRPC_VERSION,
};
use crate::read_cap::{read_line_capped, write_line, CappedLine};

/// How a child builds its codec from the settings `initialize` carries;
/// an `Err` refuses the handshake and ends the session.
pub(super) type Open<C> = Box<dyn FnOnce(&CodecSettings) -> Result<C, FolderCodecError> + Send>;

#[derive(Serialize)]
struct SuccessFrame<'a, R> {
    jsonrpc: &'static str,
    id: &'a Value,
    result: &'a R,
}

/// A codec child's whole `main`: serve stdin until it closes, the codec
/// built by `open` from the settings the `initialize` handshake carries,
/// and on a protocol failure report it on stderr and exit 1.
pub fn serve<C: FolderCodec>(
    open: impl FnOnce(&CodecSettings) -> Result<C, FolderCodecError> + Send + 'static,
) {
    let outcome = serve_session(
        std::io::stdin().lock(),
        std::io::stdout().lock(),
        Session::new(Box::new(open), MAX_CODEC_MESSAGE_BYTES),
    );
    if let Err(error) = outcome {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

/// Serve `input` line by line until it closes or the session ends.
pub(super) fn serve_session<C: FolderCodec>(
    mut input: impl BufRead,
    mut out: impl Write,
    mut session: Session<C>,
) -> Result<(), SessionError> {
    loop {
        match read_line_capped(&mut input, session.cap).map_err(SessionError::Read)? {
            CappedLine::Eof => return Ok(()),
            CappedLine::Exceeded => return Err(SessionError::TooLarge { cap: session.cap }),
            CappedLine::Line(line) => session.answer(&line, &mut out)?,
        }
    }
}

/// One codec session: it answers `initialize` once, first — building the
/// codec from the settings it carries — and every other method only
/// after it. Every answer is one line under `cap`.
pub(super) struct Session<C> {
    open: Option<Open<C>>,
    codec: Option<C>,
    cap: u64,
}

impl<C: FolderCodec> Session<C> {
    pub(super) fn new(open: Open<C>, cap: u64) -> Self {
        Self {
            open: Some(open),
            codec: None,
            cap,
        }
    }

    /// Answer one request line on `out`. A request the session refuses
    /// is answered with its JSON-RPC error and ends the session
    /// ([`SessionError::Refused`]); a codec's refusal or failure is
    /// answered and the session goes on.
    pub(super) fn answer(&mut self, line: &[u8], out: &mut impl Write) -> Result<(), SessionError> {
        let cap = self.cap;
        let request = match decode_request_as::<&RawValue>(line.trim_ascii_end()) {
            Ok(request) => request,
            Err(error) => return refuse(out, cap, Value::Null, error.code(), error.to_string()),
        };
        let Some(id) = request.id else {
            return refuse(
                out,
                cap,
                Value::Null,
                INVALID_REQUEST,
                format!("the codec wire has no notifications: '{}'", request.method),
            );
        };
        let request = match CodecRequest::from_parts(&request.method, request.params) {
            Ok(request) => request,
            Err(error) => return refuse(out, cap, id, error.code, error.message),
        };
        match (&self.codec, request) {
            (None, CodecRequest::Initialize(params)) => {
                if params.protocol != CODEC_PROTOCOL {
                    return refuse(
                        out,
                        cap,
                        id,
                        INVALID_PARAMS,
                        format!(
                            "unsupported codec protocol '{}': this codec speaks '{CODEC_PROTOCOL}'",
                            params.protocol
                        ),
                    );
                }
                let open = self
                    .open
                    .take()
                    .expect("a session without its codec still holds its open");
                let codec = match open(&params.settings) {
                    Ok(codec) => codec,
                    Err(error) => {
                        let (code, message) = failure(&error);
                        return refuse(out, cap, id, code, message);
                    }
                };
                let result = InitializeResult {
                    protocol: CODEC_PROTOCOL.to_string(),
                    codec: codec.info().clone(),
                };
                self.codec = Some(codec);
                answer(out, &id, Ok(&result), cap)
            }
            (None, request) => {
                let message = format!("'{}' before 'initialize'", request.method().as_str());
                refuse(out, cap, id, INVALID_REQUEST, message)
            }
            (Some(_), CodecRequest::Initialize(_)) => {
                let message = "the session is already initialized".to_string();
                refuse(out, cap, id, INVALID_REQUEST, message)
            }
            (Some(codec), CodecRequest::Select(params)) => {
                let outcome = codec
                    .select(&params.paths, params.ontology.as_deref())
                    .map(|paths| SelectResult { paths });
                answer(out, &id, outcome.as_ref(), cap)
            }
            (Some(codec), CodecRequest::Decode(params)) => {
                let outcome = codec.decode(params.input()).map(DecodeResult::from);
                answer(out, &id, outcome.as_ref(), cap)
            }
            (Some(codec), CodecRequest::Encode(params)) => {
                let outcome = codec.encode(params.input()).map(EncodeResult::from);
                answer(out, &id, outcome.as_ref(), cap)
            }
            (Some(codec), CodecRequest::Check(params)) => {
                let outcome = codec.check(
                    &params.paths,
                    &params.files,
                    &params.delta,
                    params.ontology.as_deref(),
                );
                answer(out, &id, outcome.as_ref(), cap)
            }
            (Some(codec), CodecRequest::ImplicitKeys(params)) => {
                let outcome = codec
                    .implicit_keys(&params.state)
                    .map(|keys| ImplicitKeysResult { keys });
                answer(out, &id, outcome.as_ref(), cap)
            }
            (Some(codec), CodecRequest::LegacyRelIdentities(params)) => {
                let outcome = codec
                    .legacy_rel_identities(&params.rels)
                    .map(|identities| LegacyRelIdentitiesResult { identities });
                answer(out, &id, outcome.as_ref(), cap)
            }
        }
    }
}

/// A codec call's failure as the JSON-RPC error it answers: a refusal
/// under its kind's code, any other failure as an internal error.
fn failure(error: &FolderCodecError) -> (i64, String) {
    match error {
        FolderCodecError::Codec(CodecError { kind, message }) => {
            (error_code(*kind), message.clone())
        }
        FolderCodecError::Transport(message) => (INTERNAL_ERROR, message.clone()),
    }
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

fn answer<R: Serialize>(
    out: &mut impl Write,
    id: &Value,
    outcome: Result<&R, &FolderCodecError>,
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
        Err(error) => Err(failure(error)),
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
pub(super) const TOO_LARGE_REFUSAL: &str = "the codec's error message exceeds the message cap";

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
