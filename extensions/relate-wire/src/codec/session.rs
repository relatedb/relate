//! The child side of the wire: a codec [`Session`] answering one request
//! line at a time, and [`serve`], a codec child's whole `main` over it.

use std::fmt;
use std::io::{BufRead, Write};

use relate_model::folder_codec::{CodecError, CodecSettings, FolderCodec, FolderCodecError};
use serde::Serialize;
use serde_json::value::RawValue;
use serde_json::Value;

use super::{
    capped_line, error_code, CodecMethod, CodecRequest, DecodeResult, EncodeResult,
    ImplicitKeysResult, InitializeParams, InitializeResult, LegacyRelIdentitiesResult,
    OutgoingLineError, SelectResult, CODEC_PROTOCOL, MAX_CODEC_MESSAGE_BYTES,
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

enum SessionState<C> {
    Uninitialized(Open<C>),
    Initialized(C),
    Failed,
}

/// One codec session: it answers `initialize` once, first — building the
/// codec from the settings it carries — and every other method only
/// after it. Every answer is one line under `cap`.
pub(super) struct Session<C> {
    state: SessionState<C>,
    cap: u64,
}

impl<C: FolderCodec> Session<C> {
    pub(super) fn new(open: Open<C>, cap: u64) -> Self {
        Self {
            state: SessionState::Uninitialized(open),
            cap,
        }
    }

    /// Answer one request line on `out`. A request the session refuses
    /// is answered with its JSON-RPC error and ends the session
    /// ([`SessionError::Refused`]); a codec's refusal or failure is
    /// answered and the session goes on.
    pub(super) fn answer(&mut self, line: &[u8], out: &mut impl Write) -> Result<(), SessionError> {
        let mut reply = Reply { out, cap: self.cap };
        let outcome = step(&mut self.state, line, &mut reply);
        if outcome.is_err() {
            self.state = SessionState::Failed;
        }
        outcome
    }
}

fn step<C: FolderCodec>(
    state: &mut SessionState<C>,
    line: &[u8],
    reply: &mut Reply<'_, impl Write>,
) -> Result<(), SessionError> {
    let request = match decode_request_as::<&RawValue>(line.trim_ascii_end()) {
        Ok(request) => request,
        Err(error) => return reply.refuse(&Value::Null, error.code(), error.to_string()),
    };
    let Some(id) = request.id else {
        return reply.refuse(
            &Value::Null,
            INVALID_REQUEST,
            format!("the codec wire has no notifications: '{}'", request.method),
        );
    };
    let request = match CodecRequest::from_parts(&request.method, request.params) {
        Ok(request) => request,
        Err(error) => return reply.refuse(&id, error.code, error.message),
    };
    let method = request.method();
    match request {
        CodecRequest::Initialize(params) => initialize(state, params, &id, reply),
        CodecRequest::Select(params) => serve_call(state, method, &id, reply, |codec| {
            codec
                .select(&params.paths, params.ontology.as_deref())
                .map(|paths| SelectResult { paths })
        }),
        CodecRequest::Decode(params) => serve_call(state, method, &id, reply, |codec| {
            codec.decode(params.input()).map(DecodeResult::from)
        }),
        CodecRequest::Encode(params) => serve_call(state, method, &id, reply, |codec| {
            codec.encode(params.input()).map(EncodeResult::from)
        }),
        CodecRequest::Check(params) => serve_call(state, method, &id, reply, |codec| {
            codec.check(
                &params.paths,
                &params.files,
                &params.delta,
                params.ontology.as_deref(),
            )
        }),
        CodecRequest::ImplicitKeys(params) => serve_call(state, method, &id, reply, |codec| {
            codec
                .implicit_keys(&params.state)
                .map(|keys| ImplicitKeysResult { keys })
        }),
        CodecRequest::LegacyRelIdentities(params) => {
            serve_call(state, method, &id, reply, |codec| {
                codec
                    .legacy_rel_identities(&params.rels)
                    .map(|identities| LegacyRelIdentitiesResult { identities })
            })
        }
    }
}

fn initialize<C: FolderCodec>(
    state: &mut SessionState<C>,
    params: InitializeParams<'_>,
    id: &Value,
    reply: &mut Reply<'_, impl Write>,
) -> Result<(), SessionError> {
    let open = match std::mem::replace(state, SessionState::Failed) {
        SessionState::Uninitialized(open) => open,
        SessionState::Initialized(_) => {
            return reply.refuse(
                id,
                INVALID_REQUEST,
                "the session is already initialized".to_string(),
            );
        }
        SessionState::Failed => return reply.refuse_failed(id),
    };
    if params.protocol != CODEC_PROTOCOL {
        return reply.refuse(
            id,
            INVALID_PARAMS,
            format!(
                "unsupported codec protocol '{}': this codec speaks '{CODEC_PROTOCOL}'",
                params.protocol
            ),
        );
    }
    let codec = match open(&params.settings) {
        Ok(codec) => codec,
        Err(error) => {
            let (code, message) = failure(&error);
            return reply.refuse(id, code, message);
        }
    };
    let result = InitializeResult {
        protocol: CODEC_PROTOCOL.to_string(),
        codec: codec.info().clone(),
    };
    reply.respond(id, &result)?;
    *state = SessionState::Initialized(codec);
    Ok(())
}

fn serve_call<C: FolderCodec, R: Serialize>(
    state: &SessionState<C>,
    method: CodecMethod,
    id: &Value,
    reply: &mut Reply<'_, impl Write>,
    call: impl FnOnce(&C) -> Result<R, FolderCodecError>,
) -> Result<(), SessionError> {
    match state {
        SessionState::Initialized(codec) => reply.outcome(id, call(codec)),
        SessionState::Uninitialized(_) => reply.refuse(
            id,
            INVALID_REQUEST,
            format!("'{}' before 'initialize'", method.as_str()),
        ),
        SessionState::Failed => reply.refuse_failed(id),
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

struct Reply<'a, W> {
    out: &'a mut W,
    cap: u64,
}

impl<W: Write> Reply<'_, W> {
    fn respond<R: Serialize>(&mut self, id: &Value, result: &R) -> Result<(), SessionError> {
        let frame = SuccessFrame {
            jsonrpc: JSONRPC_VERSION,
            id,
            result,
        };
        match capped_line(&frame, self.cap) {
            Ok(line) => self.write(&line, "response"),
            Err(error @ OutgoingLineError::TooLarge { .. }) => self.error(
                id,
                INTERNAL_ERROR,
                &format!("the codec's response: {error}"),
                "response",
            ),
            Err(OutgoingLineError::Unencodable { detail }) => {
                Err(SessionError::Unencodable { detail })
            }
        }
    }

    fn outcome<R: Serialize>(
        &mut self,
        id: &Value,
        outcome: Result<R, FolderCodecError>,
    ) -> Result<(), SessionError> {
        match outcome {
            Ok(result) => self.respond(id, &result),
            Err(error) => {
                let (code, message) = failure(&error);
                self.error(id, code, &message, "response")
            }
        }
    }

    fn refuse(&mut self, id: &Value, code: i64, message: String) -> Result<(), SessionError> {
        self.error(id, code, &message, "refusal")?;
        Err(SessionError::Refused { code, message })
    }

    fn refuse_failed(&mut self, id: &Value) -> Result<(), SessionError> {
        self.refuse(id, INVALID_REQUEST, "the session has failed".to_string())
    }

    fn error(
        &mut self,
        id: &Value,
        code: i64,
        message: &str,
        what: &'static str,
    ) -> Result<(), SessionError> {
        let line = error_line(id, code, message, self.cap)?;
        self.write(&line, what)
    }

    fn write(&mut self, line: &str, what: &'static str) -> Result<(), SessionError> {
        write_line(self.out, line).map_err(|source| SessionError::Write { what, source })
    }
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
