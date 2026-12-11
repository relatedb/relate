//! The folder codec bridge (ADR-0834 §1, §5): the host's one
//! [`FolderCodec`] for an installed codec, driving its `kind: codec` child
//! over `relate-codec/1`.
//!
//! The bridge keeps one codec session per store (ADR-0837 §1): the child
//! is spawned and initialized once, then answers every `select`,
//! `decode`, `encode` and `check` — the commit gate checks every commit
//! of a codec that refuses at commit. Each call is bound
//! by the message cap and one deadline. A codec refusal keeps the session
//! and reaches the engine as a [`FolderCodecError::Codec`], its kind kept;
//! a request the bridge cannot send (past the message cap, or not
//! encodable) is refused before it reaches the child, the session kept;
//! any other failure kills and reaps the child and is the transport's,
//! and the next call spawns a fresh one, as it does when the child exited
//! between calls. A fresh session's handshake must declare what the first
//! one did — every [`CodecInfo`] member — or the call refuses. Every
//! failure fails the open, the commit or the checkpoint closed before a
//! file is touched. The two optional methods (`implicitKeys`,
//! `legacyRelIdentities`) read a child's `-32601` as their empty answer.
//! A codec that needs more than [`RESPAWN_BUDGET`] fresh sessions within
//! [`RESPAWN_WINDOW`] latches the bridge failed: every later call refuses
//! until the store is reopened.
//!
//! Before every spawn the package directory and the executable are
//! resolved through their links: the executable must sit inside the
//! package directory, and on unix the extensions directory holding the
//! package, the package directory and the executable must each be owned
//! by the user running the host (or root) and writable by their owner
//! alone. A store that pins its codec's SHA-256 has the resolved
//! executable's bytes digested then too — the first session's and every
//! respawn's — so a package changed under a running store never serves
//! it. The child is spawned by that resolved path, so a file swapped in
//! between the checks and the exec — by an account that can already
//! write the owner-only package directory — is the residual race.
//!
//! The child runs isolated ([`child::isolated_command`]): its environment
//! cleared to the variables it needs to start, its working directory its
//! package directory, and on unix its own process group, killed whole
//! when its session breaks. Refusals name the package and its version,
//! never a host path; what the child says on stderr goes to the host's
//! own stderr, sanitized, never into an error a remote client reads.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

use relate::folder_codec::{
    check_view_file_name, CheckAnswer, CodecError, CodecInfo, CodecOntology, CodecRel,
    CodecSettings, CodecState, DecodeInput, Decoded, EncodeInput, Encoded, FolderCodec,
    FolderCodecError, FolderFile, GraphDelta,
};
use relate_formatter::sanitize_error_text;
use relate_wire::codec::{
    decode_response, CodecMethod, CodecRequest, CodecWireError, DecodeResult, EncodeResult,
    ImplicitKeysResult, InitializeResult, LegacyRelIdentitiesResult, SelectResult,
    MAX_CODEC_MESSAGE_BYTES,
};
use relate_wire::mcp::{RpcError, METHOD_NOT_FOUND};
use relate_wire::read_cap::{write_line, DeadlineReader, LineArrival};
use serde::de::DeserializeOwned;

use crate::child::{self, ChildError, Drain, PipedChild, Worker};
use crate::registry::CodecEntry;

/// How long one codec call may take, from request to answer.
pub const CODEC_DEADLINE: Duration = Duration::from_secs(120);

/// How many fresh sessions a store's bridge may start within
/// [`RESPAWN_WINDOW`] before it latches failed.
pub(crate) const RESPAWN_BUDGET: usize = 3;

/// The window [`RESPAWN_BUDGET`] counts respawns in.
pub(crate) const RESPAWN_WINDOW: Duration = Duration::from_secs(60);

const STDERR_GRACE: Duration = Duration::from_secs(1);

/// How often a closing session looks for its child's exit: std has no
/// bounded wait on a child.
const EXIT_POLL: Duration = Duration::from_millis(5);

/// An installed codec child as a [`FolderCodec`]: its [`CodecInfo`] is
/// the validated handshake's, named by the manifest's `format` — the
/// store's codec name — and versioned by the package.
pub struct CodecBridge {
    launcher: Launcher,
    info: CodecInfo,
    slot: Mutex<Slot>,
}

/// The store's session, the respawns it started within the window, and
/// whether the budget latched the bridge failed.
struct Slot {
    session: Option<Session>,
    respawns: Vec<Instant>,
    latched: bool,
}

impl Slot {
    /// Count one respawn against the budget; `false` once the window
    /// already holds [`RESPAWN_BUDGET`] of them, latching the slot.
    fn admit_respawn(&mut self, now: Instant) -> bool {
        self.respawns
            .retain(|at| now.duration_since(*at) < RESPAWN_WINDOW);
        if self.respawns.len() >= RESPAWN_BUDGET {
            self.latched = true;
            return false;
        }
        self.respawns.push(now);
        true
    }
}

impl fmt::Debug for CodecBridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodecBridge")
            .field("launcher", &self.launcher)
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}

/// What a handshake declares beyond its identity, as a refusal names it:
/// the defaults of the later members unspoken.
fn describe(info: &CodecInfo) -> String {
    let quoted = |names: &[String]| {
        names
            .iter()
            .map(|name| format!("'{}'", sanitize_error_text(name)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut text = format!(
        "file extensions [{}], {}, refusing at {}",
        quoted(&info.file_extensions),
        if info.wants_ontology {
            "the ontology"
        } else {
            "no ontology"
        },
        info.refusal_point.as_str()
    );
    if info.walks_hidden_files {
        text.push_str(", hidden files");
    }
    if !info.view_file_names.is_empty() {
        text.push_str(&format!(", views [{}]", quoted(&info.view_file_names)));
    }
    if !info.checks_loaded_graph {
        text.push_str(", its loaded graph unchecked");
    }
    text
}

/// Why a codec exchange failed: the codec refused (its session stays),
/// the request could not be sent (its session stays), the child does not
/// serve an optional method (its session stays), or the session broke —
/// its child killed and reaped.
enum CallError {
    Refused(CodecError),
    Unsent(String),
    Unserved,
    Broken(String),
}

/// Why an installed codec could not be started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectError {
    /// The executable's SHA-256 is not the one the store pins.
    Digest(String),
    /// The child could not be spawned, or its handshake failed.
    Failed(String),
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Digest(message) | Self::Failed(message) => f.write_str(message),
        }
    }
}

impl CodecBridge {
    /// Run the `initialize` handshake — the child must answer the
    /// manifest's name and version — and build the bridge from it. The
    /// session stays open for the store's calls. With `sha256`, every
    /// spawn first digests the executable and refuses another.
    pub fn connect(
        entry: &CodecEntry,
        sha256: Option<&str>,
        settings: CodecSettings,
        deadline: Duration,
    ) -> Result<Self, ConnectError> {
        let launcher = Launcher {
            package: entry.manifest.name.clone(),
            version: entry.manifest.version.clone(),
            package_dir: entry.package_dir.clone(),
            executable: entry.manifest.executable.clone(),
            sha256: sha256.map(str::to_ascii_lowercase),
            settings,
            deadline,
        };
        let (session, declared) = launcher.start()?;
        Ok(Self {
            launcher,
            info: CodecInfo {
                name: entry.manifest.format.clone(),
                ..declared
            },
            slot: Mutex::new(Slot {
                session: Some(session),
                respawns: Vec::new(),
                latched: false,
            }),
        })
    }

    /// The handshake as `check` reports it.
    pub fn file_extensions(&self) -> &[String] {
        &self.info.file_extensions
    }

    /// Whether the store's session can serve the next call without a
    /// respawn — the decision [`Self::call`] makes, observable to tests.
    #[cfg(test)]
    fn session_usable(&self) -> bool {
        self.slot
            .lock()
            .expect("the codec session is not poisoned")
            .session
            .as_mut()
            .is_some_and(Session::usable)
    }

    /// One call on the store's session — a fresh one, whose handshake
    /// must answer the recorded facts, when the last broke or its child
    /// exited, within the respawn budget. A codec refusal stays typed and
    /// keeps the session, as does a request the bridge cannot send; a
    /// broken session is dropped and its failure is the transport's.
    fn call<T: DeserializeOwned>(&self, request: CodecRequest<'_>) -> Result<T, FolderCodecError> {
        self.call_optional(request)?.ok_or_else(|| {
            FolderCodecError::Transport("the codec does not serve a required method".into())
        })
    }

    /// [`Self::call`] for an optional method too: `None` when the child
    /// does not serve it.
    fn call_optional<T: DeserializeOwned>(
        &self,
        request: CodecRequest<'_>,
    ) -> Result<Option<T>, FolderCodecError> {
        let mut slot = self
            .slot
            .lock()
            .map_err(|_| FolderCodecError::Transport("the codec session is poisoned".into()))?;
        if slot.latched {
            return Err(FolderCodecError::Transport(self.latched_message()));
        }
        // A dead session is dropped here, so its teardown runs before its
        // replacement spawns.
        let live = slot
            .session
            .take()
            .and_then(|mut session| session.usable().then_some(session));
        let session = match live {
            Some(session) => session,
            None if slot.admit_respawn(Instant::now()) => {
                self.respawn().map_err(FolderCodecError::Transport)?
            }
            None => return Err(FolderCodecError::Transport(self.latched_message())),
        };
        let session = slot.session.insert(session);
        match session.exchange(&request, self.launcher.deadline) {
            Ok(answer) => Ok(Some(answer)),
            Err(CallError::Unserved) => Ok(None),
            Err(CallError::Refused(refusal)) => Err(FolderCodecError::Codec(CodecError {
                kind: refusal.kind,
                message: sanitize_error_text(&refusal.message),
            })),
            Err(CallError::Unsent(message)) => Err(FolderCodecError::Transport(message)),
            Err(CallError::Broken(message)) => {
                slot.session = None;
                Err(FolderCodecError::Transport(message))
            }
        }
    }

    /// Why a latched bridge refuses every call.
    fn latched_message(&self) -> String {
        format!(
            "{} restarted {RESPAWN_BUDGET} times within {RESPAWN_WINDOW:?}; it serves no more \
             calls until the store is reopened",
            self.launcher.label()
        )
    }

    /// A fresh session for a store whose last one broke or exited: its
    /// handshake must declare what the first session did, which the
    /// store's open was built on.
    fn respawn(&self) -> Result<Session, String> {
        let (mut session, declared) = self.launcher.start().map_err(|e| e.to_string())?;
        let opened = CodecInfo {
            name: declared.name.clone(),
            ..self.info.clone()
        };
        if declared != opened {
            return Err(session.fail(format!(
                "the restarted codec declared {}, but the store opened with {}",
                describe(&declared),
                describe(&opened)
            )));
        }
        Ok(session)
    }
}

/// Every member of a call's input rides the wire — the recorded state,
/// the value-encoding marker and the vector-indexed properties beside the
/// files and the ontology — and the codec's answered state is the one the
/// load or the checkpoint leaves (none answered: empty).
impl FolderCodec for CodecBridge {
    fn info(&self) -> &CodecInfo {
        &self.info
    }

    fn select(
        &self,
        paths: &[String],
        ontology: Option<&CodecOntology>,
    ) -> Result<Vec<String>, FolderCodecError> {
        self.call(CodecRequest::select(paths, ontology))
            .map(|selected: SelectResult| selected.paths)
    }

    fn decode(&self, input: DecodeInput<'_>) -> Result<Decoded, FolderCodecError> {
        self.call::<DecodeResult>(CodecRequest::decode(input))
            .map(Decoded::from)
    }

    fn encode(&self, input: EncodeInput<'_>) -> Result<Encoded, FolderCodecError> {
        self.call::<EncodeResult>(CodecRequest::encode(input))
            .map(Encoded::from)
    }

    fn check(
        &self,
        paths: &[String],
        files: &[FolderFile],
        delta: &GraphDelta,
        ontology: Option<&CodecOntology>,
    ) -> Result<CheckAnswer, FolderCodecError> {
        self.call(CodecRequest::check(paths, files, delta, ontology))
    }

    fn implicit_keys(
        &self,
        state: &CodecState,
    ) -> Result<BTreeMap<String, String>, FolderCodecError> {
        Ok(self
            .call_optional::<ImplicitKeysResult>(CodecRequest::implicit_keys(state))?
            .map(|answer| answer.keys)
            .unwrap_or_default())
    }

    fn legacy_rel_identities(
        &self,
        rels: &[CodecRel],
    ) -> Result<Vec<Option<String>>, FolderCodecError> {
        Ok(self
            .call_optional::<LegacyRelIdentitiesResult>(CodecRequest::legacy_rel_identities(rels))?
            .map_or_else(|| vec![None; rels.len()], |answer| answer.identities))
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
/// handshake must answer, its directory and its executable (relative to
/// it) and the digest it must have, the settings its handshake carries
/// and the per-call deadline.
#[derive(Debug)]
struct Launcher {
    package: String,
    version: String,
    package_dir: PathBuf,
    executable: PathBuf,
    sha256: Option<String>,
    settings: CodecSettings,
    deadline: Duration,
}

impl Launcher {
    /// The package as every refusal names it.
    fn label(&self) -> String {
        format!(
            "codec package '{}' {}",
            sanitize_error_text(&self.package),
            sanitize_error_text(&self.version)
        )
    }

    fn refusal(&self, detail: impl fmt::Display) -> ConnectError {
        ConnectError::Failed(format!("{}: {detail}", self.label()))
    }

    /// Resolve and check the executable, check the pinned digest, spawn
    /// one isolated session and run the `initialize` handshake,
    /// validating it ([`Self::validate`]).
    fn start(&self) -> Result<(Session, CodecInfo), ConnectError> {
        let (package_dir, executable) = self.resolve()?;
        self.verify_digest(&executable)?;
        let mut session = Session::spawn(
            child::isolated_command(&executable, &package_dir),
            self.label(),
        )
        .map_err(|error| self.refusal(error))?;
        let answered = match session
            .exchange::<InitializeResult>(&CodecRequest::initialize(&self.settings), self.deadline)
        {
            Ok(result) => result.into_info().map_err(|e| e.to_string()),
            Err(CallError::Refused(refusal)) => Err(CodecWireError::Codec(refusal).to_string()),
            Err(CallError::Unserved) => Err("the codec does not serve 'initialize'".to_string()),
            Err(CallError::Unsent(message) | CallError::Broken(message)) => {
                return Err(ConnectError::Failed(message))
            }
        };
        match answered.and_then(|info| self.validate(info)) {
            Ok(facts) => Ok((session, facts)),
            Err(message) => Err(ConnectError::Failed(session.fail(message))),
        }
    }

    /// The package directory and the executable, each resolved through
    /// its links: the executable must resolve inside the directory, and
    /// on unix the extensions directory holding the package, the package
    /// directory and the executable must each pass [`check_trusted`].
    fn resolve(&self) -> Result<(PathBuf, PathBuf), ConnectError> {
        let extensions_dir = self
            .package_dir
            .parent()
            .map(std::fs::canonicalize)
            .ok_or_else(|| self.refusal("its package directory has no extensions directory"))?
            .map_err(|e| self.refusal(format!("cannot resolve its extensions directory: {e}")))?;
        check_trusted(&extensions_dir, "extensions directory")
            .map_err(|detail| self.refusal(detail))?;
        let package_dir = std::fs::canonicalize(&self.package_dir)
            .map_err(|e| self.refusal(format!("cannot resolve its package directory: {e}")))?;
        check_trusted(&package_dir, "package directory").map_err(|detail| self.refusal(detail))?;
        let executable = std::fs::canonicalize(package_dir.join(&self.executable))
            .map_err(|e| self.refusal(format!("cannot resolve its executable: {e}")))?;
        if !executable.starts_with(&package_dir) {
            return Err(self.refusal("its executable resolves outside the package directory"));
        }
        check_trusted(&executable, "executable").map_err(|detail| self.refusal(detail))?;
        Ok((package_dir, executable))
    }

    /// The executable's SHA-256 against the pinned one; nothing pinned
    /// admits any executable.
    fn verify_digest(&self, executable: &Path) -> Result<(), ConnectError> {
        let Some(pinned) = &self.sha256 else {
            return Ok(());
        };
        let actual = file_sha256(executable)
            .map_err(|e| self.refusal(format!("cannot read its executable: {e}")))?;
        if &actual == pinned {
            return Ok(());
        }
        Err(ConnectError::Digest(format!(
            "{}: its executable has sha256 {actual}, not the pinned {pinned}",
            self.label()
        )))
    }

    /// The one handshake validator, for the first session and every
    /// respawn: the protocol (already checked), the package's name and
    /// version, then every declared view file name
    /// ([`check_view_file_name`]). A respawn compares the rest itself
    /// ([`CodecBridge::respawn`]).
    fn validate(&self, info: CodecInfo) -> Result<CodecInfo, String> {
        if (info.name.as_str(), info.version.as_str()) != (&self.package, &self.version) {
            return Err(format!(
                "the codec answered initialize as '{} {}', but its manifest names '{} {}'",
                sanitize_error_text(&info.name),
                sanitize_error_text(&info.version),
                sanitize_error_text(&self.package),
                sanitize_error_text(&self.version)
            ));
        }
        for name in &info.view_file_names {
            if let Err(refusal) = check_view_file_name(name) {
                return Err(format!(
                    "the codec declared the view file name '{}': {refusal}",
                    sanitize_error_text(name)
                ));
            }
        }
        Ok(info)
    }
}

/// Refuse a launch path — `what` names which — another account could
/// change: on unix, one owned by neither the process's effective user
/// nor root, or carrying any group or other write bit
/// ([`untrusted_by`]).
#[cfg(unix)]
fn check_trusted(path: &Path, what: &str) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path).map_err(|e| format!("cannot read its {what}: {e}"))?;
    // SAFETY: `geteuid` takes no arguments and cannot fail.
    let euid = unsafe { libc::geteuid() };
    match untrusted_by(what, metadata.mode(), metadata.uid(), euid) {
        Some(refusal) => Err(refusal),
        None => Ok(()),
    }
}

#[cfg(not(unix))]
fn check_trusted(_path: &Path, _what: &str) -> Result<(), String> {
    Ok(())
}

/// Why a launch path with `mode`, owned by `owner`, is not one a process
/// running as `euid` may trust — `None` when it is: its owner must be
/// `euid` or root, and no group or other write bit may be set.
#[cfg(unix)]
fn untrusted_by(what: &str, mode: u32, owner: u32, euid: u32) -> Option<String> {
    if owner != euid && owner != 0 {
        return Some(format!(
            "its {what} is owned by another account (uid {owner}); it must be owned by the \
             user running relate (uid {euid}) or by root"
        ));
    }
    (mode & 0o022 != 0).then(|| {
        format!(
            "its {what} is writable by group or others (mode {:03o}); clear the group and \
             other write bits",
            mode & 0o777
        )
    })
}

/// The lowercase hex SHA-256 of the file at `path`, read in chunks.
fn file_sha256(path: &Path) -> std::io::Result<String> {
    use sha2::Digest;
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = sha2::Sha256::new();
    let mut chunk = [0u8; 64 * 1024];
    loop {
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => hasher.update(&chunk[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// The host's stderr line reporting what a failed child said on its
/// stderr, sanitized; `None` when it said nothing.
fn stderr_report(label: &str, stderr: &str) -> Option<String> {
    (!stderr.is_empty()).then(|| {
        format!(
            "relate: {label} wrote on stderr: {}",
            sanitize_error_text(stderr)
        )
    })
}

/// One spawned codec child serving many calls: its input fed line by
/// line through a writer thread, its answers read under the cap. Every
/// session ends through its one teardown ([`Self::shut_down`]): a failed
/// one kills the child at once and reports its stderr ([`Self::fail`]),
/// a dropped one closes the child's input and gives it a grace to exit.
struct Session {
    child: Child,
    /// Whether the child has been reaped — its process group killed just
    /// before, while it was unreaped: no later kill may name the group.
    exited: bool,
    /// The package, as the host's stderr report names it.
    label: String,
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
    fn spawn(command: Command, label: String) -> Result<Self, String> {
        let PipedChild {
            child,
            mut stdin,
            stdout,
            stderr_drain,
        } = child::spawn_command(command).map_err(|error| match error {
            ChildError::NotExecutable { .. } => "its executable is not executable".to_string(),
            error => error.to_string(),
        })?;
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
            exited: false,
            label,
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
        self.pipes.is_some() && !self.reap_if_exited()
    }

    /// Whether the child has exited, reaping it — its process group
    /// killed before the reap, while the group's id is still the child's
    /// ([`child::reap_exited`]).
    fn reap_if_exited(&mut self) -> bool {
        if !self.exited && child::reap_exited(&mut self.child) {
            self.exited = true;
        }
        self.exited
    }

    /// Kill the child's process group (unless the child was already
    /// reaped: only an unreaped child's id is still its group's) and the
    /// child, and reap it.
    fn kill(&mut self) {
        if !self.exited {
            child::kill_group(&self.child);
            self.exited = true;
        }
        child::kill_and_reap(&mut self.child);
    }

    /// Reap a child asked to exit, killing it if it still runs after
    /// `grace`.
    fn reap_within(&mut self, grace: Duration) {
        let until = Instant::now() + grace;
        while !self.reap_if_exited() {
            if Instant::now() >= until {
                return self.kill();
            }
            std::thread::sleep(EXIT_POLL);
        }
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
        match self.round_trip(request.method(), line, id, budget) {
            Err(CallError::Broken(message)) => Err(CallError::Broken(self.fail(message))),
            outcome => outcome,
        }
    }

    /// One sent line and its answer: the answer, the codec's refusal, an
    /// optional method the child does not serve, or why the session broke
    /// (before the child is killed).
    fn round_trip<T: DeserializeOwned>(
        &mut self,
        method: CodecMethod,
        line: String,
        id: u64,
        budget: Duration,
    ) -> Result<T, CallError> {
        let optional = method.is_optional();
        let method = method.as_str();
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
                Err(CodecWireError::Rpc(RpcError {
                    code: METHOD_NOT_FOUND,
                    ..
                })) if optional => Err(CallError::Unserved),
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

    /// Tear the session down with its child killed, and hand `message`
    /// back unchanged: whatever the child said on stderr goes to the
    /// host's stderr, sanitized, never into the error text.
    fn fail(&mut self, message: String) -> String {
        if let Some(drain) = self.shut_down(Shutdown::Kill) {
            if let Some(report) = drain
                .join_within(STDERR_GRACE)
                .ok()
                .and_then(|stderr| stderr_report(&self.label, &stderr))
            {
                eprintln!("{report}");
            }
        }
        message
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
            Shutdown::Close => self.reap_within(STDERR_GRACE),
            Shutdown::Kill => self.kill(),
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
