//! The extension child's lifecycle, whatever protocol it speaks (ADR-0430,
//! ADR-0377): the spawn over std pipes — no shell, no argv — with its
//! stderr drained from the start, the command mount's one-line request
//! envelope, the helper threads whose results are joined once, the reap,
//! and the one exit classification. The command
//! mount (`protocol`, `mcp`), the `extension check` verb and the codec
//! bridge (`codec`) all run their children through it.

use std::io::BufReader;
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use relate_wire::read_cap::{drain_stderr, write_line};
use serde_json::{Map, Value};

/// A failed extension child (ADR-0430 §2, §4, §5), whatever protocol it
/// speaks.
///
/// The refusals are typed variants with pinned texts, the `HostError`
/// pattern's sibling on the wire: the CLI renders each as one `Error:` line
/// and exits 1, and tests assert the wording here in one place. The child's
/// own words (a non-zero exit's stderr) ride the variants that collected
/// them; they are rendered through `print_error`'s sanitization, never raw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChildError {
    /// The extension's executable was not found or is not executable.
    NotExecutable {
        /// The executable path, as the manifest resolved it.
        exe: String,
    },
    /// Spawning the child failed for another reason.
    SpawnFailed(String),
    /// Writing the request envelope to the child's stdin failed — the
    /// child died before the handshake, or the pipe broke.
    EnvelopeWriteFailed(String),
    /// Waiting for the child's exit failed.
    WaitFailed(String),
    /// The child's stderr drain thread failed before it could hand over
    /// what it retained.
    StderrJoinFailed,
    /// The child exited non-zero — its stderr rides along, trimmed.
    ExitFailed {
        /// The child's exit code.
        code: i32,
        /// The child's trimmed stderr, empty when it said nothing.
        stderr: String,
    },
    /// The child died to a signal before finishing its session — the
    /// killed-child runtime failure (ADR-0430 §4–§5). On unix the signal
    /// is named; where the platform does not name it, `None`.
    KilledBySignal {
        /// The signal the child died to, where the platform names one.
        signal: Option<i32>,
        /// The child's trimmed stderr, empty when it said nothing.
        stderr: String,
    },
}

/// The child's stderr as a failure line's suffix — the one rendering
/// every variant that carries a child's stderr appends: nothing when the
/// child said nothing, `: {stderr}` when it spoke. The two variants that
/// render it ([`ChildError::ExitFailed`] and
/// [`ChildError::KilledBySignal`]) share this, so their tails cannot
/// drift apart.
fn write_stderr_suffix(f: &mut std::fmt::Formatter<'_>, stderr: &str) -> std::fmt::Result {
    match stderr {
        "" => Ok(()),
        stderr => write!(f, ": {stderr}"),
    }
}

impl std::fmt::Display for ChildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotExecutable { exe } => {
                write!(
                    f,
                    "the extension executable {exe} was not found or is not executable"
                )
            }
            Self::SpawnFailed(detail) => write!(f, "failed to spawn the extension child: {detail}"),
            Self::EnvelopeWriteFailed(detail) => write!(
                f,
                "failed to send the request envelope to the extension child: {detail}"
            ),
            Self::WaitFailed(detail) => {
                write!(f, "failed to wait for the extension child: {detail}")
            }
            Self::StderrJoinFailed => f.write_str("failed to collect the extension child's stderr"),
            Self::ExitFailed { code, stderr } => {
                write!(f, "the extension child exited with {code}")?;
                write_stderr_suffix(f, stderr)
            }
            Self::KilledBySignal { signal, stderr } => {
                match signal {
                    Some(signal) => write!(
                        f,
                        "the extension child was killed by signal {signal} before finishing its session"
                    )?,
                    None => f.write_str(
                        "the extension child was killed before finishing its session",
                    )?,
                }
                write_stderr_suffix(f, stderr)
            }
        }
    }
}

/// Kill and reap a child — the one statement of the mount's reaping
/// policy (ADR-0377: nothing more is read, the child never outlives the
/// error it caused), consulted by the spawn failure path, the refusal
/// path, and `Drop`.
pub(crate) fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// How often [`reap_within`] looks for the child's exit: std has no
/// bounded wait on a child.
const EXIT_POLL: Duration = Duration::from_millis(5);

/// Reap a child that was asked to exit, killing it if it is still running
/// after `grace` (or its status cannot be read) — [`kill_and_reap`]'s
/// bounded sibling, for an owner done with its child (the codec bridge's
/// closed session). Nothing classifies the exit: that owner hears nothing
/// more from the child.
pub(crate) fn reap_within(child: &mut Child, grace: Duration) {
    let until = std::time::Instant::now() + grace;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if std::time::Instant::now() < until => std::thread::sleep(EXIT_POLL),
            Ok(None) | Err(_) => return kill_and_reap(child),
        }
    }
}

/// A child spawned over the mount's std pipes, before the envelope wrote
/// anything: the process, its three handles, and the stderr drain already
/// running. The one spawn the mount uses, so the pipe setup — no shell, no
/// argv, a drained stderr — has one home.
pub(crate) struct PipedChild {
    /// The spawned process.
    pub(crate) child: Child,
    /// The child's stdin, still open: the caller writes the envelope and
    /// keeps it open — the child's responses arrive there.
    pub(crate) stdin: std::process::ChildStdin,
    /// The child's stdout, capped-read ready.
    pub(crate) stdout: BufReader<ChildStdout>,
    /// The stderr drain, joined when the child is reaped.
    pub(crate) stderr_drain: Drain,
}

/// Spawn `exe` over the mount's three std pipes and start the stderr drain
/// (ADR-0430 §1, ADR-0377's drain rule). Existence is spawn-time, so a
/// missing or non-executable path is the typed
/// [`ChildError::NotExecutable`] the mount renders. `current_dir` is the
/// child's working directory: `None` inherits the host's — what the `run`
/// mount passes, so the child sees the user's invocation cwd — and a caller
/// that owns a stable directory (the tests) pins it there, so no transient
/// host-side cwd swap can reach the child.
pub(crate) fn spawn_piped(
    exe: &Path,
    current_dir: Option<&Path>,
) -> Result<PipedChild, ChildError> {
    let mut command = Command::new(exe);
    if let Some(dir) = current_dir {
        command.current_dir(dir);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied => {
            ChildError::NotExecutable {
                exe: exe.display().to_string(),
            }
        }
        _ => ChildError::SpawnFailed(e.to_string()),
    })?;
    let stdin = child
        .stdin
        .take()
        .expect("a child spawned with piped stdin has a stdin handle");
    let stdout = child
        .stdout
        .take()
        .expect("a child spawned with piped stdout has a stdout handle");
    let stderr = child
        .stderr
        .take()
        .expect("a child spawned with piped stderr has a stderr handle");
    // Drain stderr on its own thread before anything can block: the
    // child must never stall on a full stderr pipe while the host is
    // writing the envelope or waiting for requests (the `git log` reader's
    // rule, ADR-0377; the drain and its bound are `read_cap`'s one
    // shared helper).
    let stderr_drain = Drain(Worker::spawn(move || drain_stderr(stderr, "extension")));
    Ok(PipedChild {
        child,
        stdin,
        stdout: BufReader::new(stdout),
        stderr_drain,
    })
}

/// Write the request envelope as one compact JSON line (ADR-0430 §6): the
/// child's whole input before the MCP handshake. The caller owns the
/// handle's lifetime and keeps it open — the child writes its requests on
/// stdout and reads the host's responses from stdin.
pub(crate) fn write_envelope_line(
    stdin: &mut std::process::ChildStdin,
    envelope: &Map<String, Value>,
) -> Result<(), ChildError> {
    let line = serde_json::to_string(envelope)
        .map_err(|e| ChildError::EnvelopeWriteFailed(e.to_string()))?;
    tolerate_closed_pipe(write_line(stdin, &line))
        .map_err(|error| ChildError::EnvelopeWriteFailed(error.to_string()))
}

/// A write to a child's stdin, with the one failure the mount tolerates:
/// the child exited without reading. The pipe's reader is gone, so the
/// write races the exit — a fast child closes stdin before the write is
/// scheduled — and the exit classification (or the missing answer) is the
/// failure, not the closed pipe. Every other write failure stands.
pub(crate) fn tolerate_closed_pipe(written: std::io::Result<()>) -> std::io::Result<()> {
    match written {
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        written => written,
    }
}

/// A helper thread whose result is collected exactly once: [`Self::join`]
/// and [`Self::join_within`] consume it. The result travels over a
/// channel, so a bounded join is one `recv_timeout` — never a poll.
pub(crate) struct Worker<T>(mpsc::Receiver<T>);

/// Why a bounded [`Worker::join_within`] has no result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unjoined {
    /// The thread is still running at the grace's end.
    Running,
    /// The thread ended without a usable result: it panicked, or — for a
    /// stderr [`Drain`] — its read failed.
    Died,
}

impl<T: Send + 'static> Worker<T> {
    /// Run `work` on its own thread.
    pub(crate) fn spawn(work: impl FnOnce() -> T + Send + 'static) -> Self {
        let (result, receiver) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            // A dropped receiver is an owner that stopped waiting for the
            // result (a killed session): nothing is left to hand it to.
            let _ = result.send(work());
        });
        Self(receiver)
    }

    /// The thread's result, waiting for it unbounded.
    pub(crate) fn join(self) -> Result<T, Unjoined> {
        self.0.recv().map_err(|_| Unjoined::Died)
    }

    /// The thread's result within `grace`.
    pub(crate) fn join_within(self, grace: Duration) -> Result<T, Unjoined> {
        self.0.recv_timeout(grace).map_err(|error| match error {
            mpsc::RecvTimeoutError::Timeout => Unjoined::Running,
            mpsc::RecvTimeoutError::Disconnected => Unjoined::Died,
        })
    }
}

/// The child's stderr drain, owned as one value: a join consumes it, so a
/// drain joins exactly once by construction — the mount holds one, and
/// neither the exit path nor the refusal path can join twice. Both joins
/// answer one shape: the trimmed text the drain retained, or why there is
/// none.
pub(crate) struct Drain(Worker<std::io::Result<Vec<u8>>>);

impl Drain {
    /// Join the drain and render what it retained, trimmed: the child's own
    /// words for a failed exit, never a second `Error:` line of its own.
    pub(crate) fn join(self) -> Result<String, Unjoined> {
        Self::render(self.0.join())
    }

    /// [`Self::join`] within `grace`: [`Unjoined::Running`] when the drain
    /// is still reading — a grandchild the killed child left behind can
    /// hold its stderr open — so the caller never waits on it unbounded.
    pub(crate) fn join_within(self, grace: Duration) -> Result<String, Unjoined> {
        Self::render(self.0.join_within(grace))
    }

    fn render(joined: Result<std::io::Result<Vec<u8>>, Unjoined>) -> Result<String, Unjoined> {
        let retained = joined?.map_err(|_| Unjoined::Died)?;
        Ok(String::from_utf8_lossy(&retained).trim().to_string())
    }
}

/// Wait for the child, join its stderr, and classify the exit: `Ok` for a
/// clean zero exit (the stderr is dropped: only a failure reports it), the typed [`ChildError::ExitFailed`] or
/// [`ChildError::KilledBySignal`] otherwise. The one exit classification,
/// consulted at the command mount's request stream's end inside the
/// session's framed import.
pub(crate) fn wait_and_reap(child: &mut Child, drain: Drain) -> Result<(), ChildError> {
    let status = child
        .wait()
        .map_err(|e| ChildError::WaitFailed(e.to_string()))?;
    let stderr = drain.join().map_err(|_| ChildError::StderrJoinFailed)?;
    if !status.success() {
        return Err(classify_bad_exit(status, stderr));
    }
    Ok(())
}

/// Classify a failed child exit (ADR-0430 §5): a non-zero code carries the
/// child's trimmed stderr; a death by signal is the killed-child failure,
/// the signal named where the platform names one.
fn classify_bad_exit(status: std::process::ExitStatus, stderr: String) -> ChildError {
    match status.code() {
        Some(code) => ChildError::ExitFailed { code, stderr },
        None => ChildError::KilledBySignal {
            signal: killed_by_signal(&status),
            stderr,
        },
    }
}

/// The signal a unix child died to; `None` where the platform does not
/// name one.
#[cfg(unix)]
fn killed_by_signal(status: &std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

/// The signal a child died to; `None` where the platform does not name
/// one.
#[cfg(not(unix))]
fn killed_by_signal(_status: &std::process::ExitStatus) -> Option<i32> {
    None
}
