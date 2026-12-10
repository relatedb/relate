//! The folder codec bridge (ADR-0834 §1, §5): the CLI's one
//! [`FolderCodec`], driving an installed `kind: codec` child over
//! `relate-codec/1`; the `--snapshot-format` resolution that picks it is
//! [`resolve`]'s.
//!
//! The bridge keeps one codec session per store (ADR-0837 §1): the child
//! is spawned and initialized once, then answers every `select`,
//! `decode` and `encode` — the commit gate encodes at every commit. Each call is bound
//! by the message cap and one deadline. A codec refusal keeps the session
//! and reaches the engine as a [`FolderCodecError::Codec`], its kind kept;
//! a request the bridge cannot send (past the message cap, or not
//! encodable) is refused before it reaches the child, the session kept;
//! any other failure kills and reaps the child and is the transport's,
//! and the next call spawns a fresh one, as it does when the child exited
//! between calls. A fresh session's handshake must answer the facts the
//! first one did — the files the codec reads and whether it asks for the
//! ontology — or the call refuses. Every failure fails the open, the
//! commit or the checkpoint closed before a file is touched.

use std::borrow::Cow;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use relate::folder_codec::{
    CodecError, CodecGraph, CodecOntology, EncodeGraph, FolderCodec, FolderCodecError, FolderFile,
    FolderPatch,
};
use relate_formatter::sanitize_error_text;
use relate_wire::codec::{
    decode_response, CodecInfo, CodecRequest, CodecWireError, DecodeParams, EncodeParams,
    InitializeResult, SelectParams, SelectResult, MAX_CODEC_MESSAGE_BYTES,
};
use relate_wire::read_cap::{write_line, DeadlineReader, LineArrival};
use serde::de::DeserializeOwned;

use super::child::{self, Drain, PipedChild, Unjoined, Worker};
use super::registry::CodecEntry;

pub(crate) mod resolve;

/// How long one codec call may take, from request to answer.
pub(crate) const CODEC_DEADLINE: Duration = Duration::from_secs(120);

const STDERR_GRACE: Duration = Duration::from_secs(1);

/// The folder codec an open runs with, shared with the engine.
pub(crate) type SharedCodec = Arc<dyn FolderCodec>;

/// An installed codec child as a [`FolderCodec`]: the store's codec
/// name is the manifest's `format`, its version the package's. Built
/// only from a validated handshake, which names the file extensions the
/// codec reads and whether it asks for the store's ontology.
pub(crate) struct CodecBridge {
    launcher: Launcher,
    format: String,
    facts: CodecFacts,
    session: Mutex<Option<Session>>,
}

impl fmt::Debug for CodecBridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodecBridge")
            .field("launcher", &self.launcher)
            .field("format", &self.format)
            .field("facts", &self.facts)
            .finish_non_exhaustive()
    }
}

/// What a codec's handshake declares beyond its identity: the file
/// extensions it reads and whether it asks for the store's ontology.
/// Recorded from the first session; every later one must answer the
/// same.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CodecFacts {
    file_extensions: Vec<String>,
    wants_ontology: bool,
}

impl CodecFacts {
    fn of(info: CodecInfo) -> Self {
        Self {
            file_extensions: info.file_extensions,
            wants_ontology: info.wants_ontology,
        }
    }

    /// The facts as a refusal names them.
    fn describe(&self) -> String {
        let extensions: Vec<String> = self
            .file_extensions
            .iter()
            .map(|extension| format!("'{}'", sanitize_error_text(extension)))
            .collect();
        format!(
            "file extensions [{}]{}",
            extensions.join(", "),
            if self.wants_ontology {
                " and asked for the ontology"
            } else {
                " and no ontology"
            }
        )
    }
}

/// Why a codec exchange failed: the codec refused (its session stays),
/// the request could not be sent (its session stays), or the session
/// broke — its child killed and reaped, the message carrying what it
/// said on stderr.
enum CallError {
    Refused(CodecError),
    Unsent(String),
    Broken(String),
}

impl CodecBridge {
    /// Run the `initialize` handshake — the child must answer the
    /// manifest's name and version — and build the bridge from it. The
    /// session stays open for the store's calls.
    pub(crate) fn connect(entry: &CodecEntry, deadline: Duration) -> Result<Self, String> {
        let launcher = Launcher {
            package: entry.manifest.name.clone(),
            version: entry.manifest.version.clone(),
            executable: entry.executable_path(),
            deadline,
        };
        let (session, facts) = launcher.start()?;
        Ok(Self {
            launcher,
            format: entry.manifest.format.clone(),
            facts,
            session: Mutex::new(Some(session)),
        })
    }

    /// The handshake as `check` reports it.
    pub(crate) fn file_extensions(&self) -> &[String] {
        &self.facts.file_extensions
    }

    /// Whether the store's session can serve the next call without a
    /// respawn — the decision [`Self::call`] makes, observable to tests.
    #[cfg(test)]
    fn session_usable(&self) -> bool {
        self.session
            .lock()
            .expect("the codec session is not poisoned")
            .as_mut()
            .is_some_and(Session::usable)
    }

    /// One call on the store's session — a fresh one, whose handshake
    /// must answer the recorded facts, when the last broke or its child
    /// exited. A codec refusal stays typed and keeps the session, as does
    /// a request the bridge cannot send; a broken session is dropped and
    /// its failure is the transport's.
    fn call<T: DeserializeOwned>(&self, request: CodecRequest<'_>) -> Result<T, FolderCodecError> {
        let mut slot = self
            .session
            .lock()
            .map_err(|_| FolderCodecError::Transport("the codec session is poisoned".into()))?;
        if !slot.as_mut().is_some_and(Session::usable) {
            // The dead session's teardown runs before its replacement
            // spawns.
            *slot = None;
            *slot = Some(self.respawn().map_err(FolderCodecError::Transport)?);
        }
        let session = slot.as_mut().expect("the slot holds a live session");
        match session.exchange(&request, self.launcher.deadline) {
            Ok(answer) => Ok(answer),
            Err(CallError::Refused(refusal)) => Err(FolderCodecError::Codec(CodecError {
                kind: refusal.kind,
                message: sanitize_error_text(&refusal.message),
            })),
            Err(CallError::Unsent(message)) => Err(FolderCodecError::Transport(message)),
            Err(CallError::Broken(message)) => {
                *slot = None;
                Err(FolderCodecError::Transport(message))
            }
        }
    }

    /// A fresh session for a store whose last one broke or exited: its
    /// handshake must answer the facts the first session declared, which
    /// the store's open was built on.
    fn respawn(&self) -> Result<Session, String> {
        let (mut session, facts) = self.launcher.start()?;
        if facts != self.facts {
            return Err(session.fail(format!(
                "the restarted codec declared {}, but the store opened with {}",
                facts.describe(),
                self.facts.describe()
            )));
        }
        Ok(session)
    }
}

impl FolderCodec for CodecBridge {
    fn name(&self) -> &str {
        &self.format
    }

    fn version(&self) -> &str {
        &self.launcher.version
    }

    fn wants_ontology(&self) -> bool {
        self.facts.wants_ontology
    }

    fn select(
        &self,
        paths: &[String],
        ontology: Option<&CodecOntology>,
    ) -> Result<Vec<String>, FolderCodecError> {
        self.call(CodecRequest::Select(SelectParams {
            paths: Cow::Borrowed(paths),
            ontology: ontology.map(Cow::Borrowed),
        }))
        .map(|selected: SelectResult| selected.paths)
    }

    fn decode(
        &self,
        files: &[FolderFile],
        ontology: Option<&CodecOntology>,
    ) -> Result<CodecGraph, FolderCodecError> {
        self.call(CodecRequest::Decode(DecodeParams {
            files: Cow::Borrowed(files),
            ontology: ontology.map(Cow::Borrowed),
        }))
    }

    fn encode(
        &self,
        files: &[FolderFile],
        graph: &EncodeGraph,
        ontology: Option<&CodecOntology>,
    ) -> Result<FolderPatch, FolderCodecError> {
        self.call(CodecRequest::Encode(EncodeParams {
            files: Cow::Borrowed(files),
            graph: Cow::Borrowed(graph),
            ontology: ontology.map(Cow::Borrowed),
        }))
    }
}

/// One request as its wire line — the one place the bridge frames a
/// request, under the wire's message cap.
fn request_line(request: &CodecRequest<'_>, id: u64) -> Result<String, String> {
    request
        .to_line(id)
        .map_err(|e| format!("the codec '{}' request: {e}", request.method().as_str()))
}

/// How an installed codec's sessions start: the package identity its
/// handshake must answer, its executable and the per-call deadline.
#[derive(Debug)]
struct Launcher {
    package: String,
    version: String,
    executable: PathBuf,
    deadline: Duration,
}

impl Launcher {
    /// Spawn one session and run the `initialize` handshake, validating
    /// it ([`Self::validate`]).
    fn start(&self) -> Result<(Session, CodecFacts), String> {
        let mut session = Session::spawn(&self.executable)?;
        let answered = match session
            .exchange::<InitializeResult>(&CodecRequest::initialize(), self.deadline)
        {
            Ok(result) => result.into_info().map_err(|e| e.to_string()),
            Err(CallError::Refused(refusal)) => Err(CodecWireError::Codec(refusal).to_string()),
            Err(CallError::Unsent(message) | CallError::Broken(message)) => return Err(message),
        };
        match answered.and_then(|info| self.validate(info)) {
            Ok(facts) => Ok((session, facts)),
            Err(message) => Err(session.fail(message)),
        }
    }

    /// The one handshake validator, for the first session and every
    /// respawn: the protocol (already checked), then the package's name
    /// and version. A respawn compares the facts itself
    /// ([`CodecBridge::respawn`]).
    fn validate(&self, info: CodecInfo) -> Result<CodecFacts, String> {
        if (info.name.as_str(), info.version.as_str()) != (&self.package, &self.version) {
            return Err(format!(
                "the codec answered initialize as '{} {}', but its manifest names '{} {}'",
                sanitize_error_text(&info.name),
                sanitize_error_text(&info.version),
                self.package,
                self.version
            ));
        }
        Ok(CodecFacts::of(info))
    }
}

/// One spawned codec child serving many calls: its input fed line by
/// line through a writer thread, its answers read under the cap. Every
/// session ends through its one teardown ([`Self::shut_down`]): a failed
/// one kills the child at once and reports its stderr ([`Self::fail`]),
/// a dropped one closes the child's input and gives it a grace to exit.
struct Session {
    child: Child,
    answers: DeadlineReader,
    next_id: u64,
    /// The child's input and stderr, held until the teardown takes them —
    /// `None` exactly when the session has been torn down.
    pipes: Option<Pipes>,
}

/// The parts of a session its teardown ends: the request sender (the
/// child's input, through the writer thread that owns its stdin), the
/// writer, and the stderr drain.
struct Pipes {
    requests: mpsc::Sender<String>,
    writer: Worker<std::io::Result<()>>,
    drain: Drain,
}

/// How a session's teardown treats its child.
#[derive(Clone, Copy)]
enum Shutdown {
    /// Close its input and give it [`STDERR_GRACE`] to exit before it is
    /// killed: the store is done with it.
    Close,
    /// Kill it now: the session broke.
    Kill,
}

impl Session {
    fn spawn(executable: &Path) -> Result<Self, String> {
        let PipedChild {
            child,
            mut stdin,
            stdout,
            stderr_drain,
        } = child::spawn_piped(executable, None).map_err(|e| e.to_string())?;
        // The writer owns stdin and drops it — the child's end of input —
        // once the session drops its sender.
        let (requests, lines) = mpsc::channel::<String>();
        let writer = Worker::spawn(move || {
            lines
                .iter()
                .try_for_each(|line| child::tolerate_closed_pipe(write_line(&mut stdin, &line)))
        });
        Ok(Self {
            child,
            answers: DeadlineReader::spawn(stdout, MAX_CODEC_MESSAGE_BYTES),
            next_id: 1,
            pipes: Some(Pipes {
                requests,
                writer,
                drain: stderr_drain,
            }),
        })
    }

    /// Whether the session can serve another call: not torn down, and
    /// its child still running — the one usability predicate.
    fn usable(&mut self) -> bool {
        self.pipes.is_some() && matches!(self.child.try_wait(), Ok(None))
    }

    /// Send one request and read its answer within `budget`. A request
    /// the wire cannot carry is refused before it is numbered or sent,
    /// the session kept; a codec refusal keeps the session; every other
    /// failure kills and reaps the child.
    fn exchange<T: DeserializeOwned>(
        &mut self,
        request: &CodecRequest<'_>,
        budget: Duration,
    ) -> Result<T, CallError> {
        let line = request_line(request, self.next_id).map_err(CallError::Unsent)?;
        let id = self.next_id;
        self.next_id += 1;
        match self.round_trip(request.method().as_str(), line, id, budget) {
            Err(CallError::Broken(message)) => Err(CallError::Broken(self.fail(message))),
            outcome => outcome,
        }
    }

    /// One sent line and its answer: the answer, the codec's refusal, or
    /// why the session broke (before the child is killed).
    fn round_trip<T: DeserializeOwned>(
        &mut self,
        method: &str,
        line: String,
        id: u64,
        budget: Duration,
    ) -> Result<T, CallError> {
        let sent = self
            .pipes
            .as_ref()
            .is_some_and(|pipes| pipes.requests.send(line).is_ok());
        if !sent {
            return Err(CallError::Broken(format!(
                "the codec closed its input before '{method}'"
            )));
        }
        match self.answers.next(budget) {
            Some(LineArrival::Line(line)) => match decode_response(line.trim_ascii_end(), id) {
                Ok(answer) => Ok(answer),
                Err(CodecWireError::Codec(refusal)) => Err(CallError::Refused(refusal)),
                Err(error) => Err(CallError::Broken(error.to_string())),
            },
            Some(LineArrival::Exceeded) => Err(CallError::Broken(format!(
                "the codec's '{method}' answer exceeds the {MAX_CODEC_MESSAGE_BYTES}-byte message cap"
            ))),
            Some(LineArrival::Eof) => Err(CallError::Broken(format!(
                "the codec ended before answering '{method}'"
            ))),
            Some(LineArrival::Failed(error)) => Err(CallError::Broken(format!(
                "reading the codec's '{method}' answer failed: {error}"
            ))),
            None => Err(CallError::Broken(format!(
                "the codec did not answer '{method}' within {budget:?}"
            ))),
        }
    }

    /// Tear the session down with its child killed, and render `message`
    /// with whatever the child said on stderr, sanitized — or why its
    /// stderr could not be read.
    fn fail(&mut self, message: String) -> String {
        let Some(drain) = self.shut_down(Shutdown::Kill) else {
            // Already torn down: its stderr was reported then.
            return message;
        };
        match drain.join_within(STDERR_GRACE) {
            Ok(stderr) if stderr.is_empty() => message,
            Ok(stderr) => format!("{message}: {}", sanitize_error_text(&stderr)),
            Err(Unjoined::Running) => {
                format!("{message} (its stderr was still open after {STDERR_GRACE:?})")
            }
            Err(Unjoined::Died) => format!("{message} (its stderr could not be read)"),
        }
    }

    /// The session's one teardown: close the child's input, then — per
    /// `how` — give it the grace to exit or kill it at once; reap it, and
    /// join the writer (whose outcome nobody hears: a dead child broke its
    /// input pipe, and a failed session reports its own message). The
    /// stderr drain comes back for the caller to read or detach; `None`
    /// when the session was already torn down.
    fn shut_down(&mut self, how: Shutdown) -> Option<Drain> {
        let Pipes {
            requests,
            writer,
            drain,
        } = self.pipes.take()?;
        drop(requests);
        match how {
            Shutdown::Close => child::reap_within(&mut self.child, STDERR_GRACE),
            Shutdown::Kill => child::kill_and_reap(&mut self.child),
        }
        let _ = writer.join_within(STDERR_GRACE);
        Some(drain)
    }
}

impl Drop for Session {
    /// Closed input is the child's cue to exit; the drain detaches — the
    /// outcome is nobody's to hear.
    fn drop(&mut self) {
        drop(self.shut_down(Shutdown::Close));
    }
}

#[cfg(test)]
mod tests;
