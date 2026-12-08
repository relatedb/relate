//! Host-file open and locking for the single-file bundle, plus its
//! in-memory bytes form (ADR-0835). The host half is native-only; the
//! bytes constructors and the shared read-only load compile on every
//! target (ADR-0836).
#[cfg(not(target_arch = "wasm32"))]
use std::fs::File;
#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use relate_core::{Error, Result};

#[cfg(not(target_arch = "wasm32"))]
use crate::native_ownership::reject_nested;

#[cfg(not(target_arch = "wasm32"))]
use super::super::native::lease::{take_lock, LockMode, OpenAdmit};
#[cfg(not(target_arch = "wasm32"))]
use super::super::native::{native_entry_kind, NativeEntryKind, NativeVfs};
use super::catalog::load_peek;
#[cfg(not(target_arch = "wasm32"))]
use super::catalog::{init_empty, load_existing};
use super::{Bundle, BundleIo, BundleVfs, Inner};

/// How the host path is admitted before the lock is taken.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HostAdmit {
    /// Create missing parents and accept a missing file.
    Create,
    /// Create missing parents; the file itself must be created by this
    /// call. An existing entry — file, directory, or a raced-in symlink,
    /// which is never followed — is refused (ADR-0161).
    CreateExclusive,
    /// Exclusive lock of whatever is already there, including a missing file.
    Exclusive,
    /// Shared lock of an existing regular file.
    Shared,
}

#[cfg(not(target_arch = "wasm32"))]
impl HostAdmit {
    /// The lock mode this admit policy takes, from the one typed home
    /// (`LockMode` in the lease module) rather than re-derived per call
    /// site: readers take a shared lock, every writer/owner policy an
    /// exclusive one.
    pub(crate) fn lock_mode(self) -> LockMode {
        match self {
            HostAdmit::Shared => LockMode::Shared,
            HostAdmit::Create | HostAdmit::CreateExclusive | HostAdmit::Exclusive => {
                LockMode::Exclusive
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn resolve_bundle_path(path: &Path, admit: HostAdmit) -> Result<PathBuf> {
    let create = matches!(admit, HostAdmit::Create | HostAdmit::CreateExclusive);
    let exclusive = matches!(admit, HostAdmit::CreateExclusive);
    let shared = matches!(admit, HostAdmit::Shared);
    if create || shared {
        reject_nested(path)?;
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if create {
        NativeVfs::create_private_dir_all(parent)?;
    } else if shared && !parent.exists() {
        return Err(Error::storage(format!(
            "database not found: {}",
            path.display()
        )));
    }
    let parent = std::fs::canonicalize(parent)?;
    let name = path
        .file_name()
        .ok_or_else(|| Error::storage("bundle path has no file name"))?;
    let mut resolved = parent.join(name);
    match std::fs::symlink_metadata(&resolved) {
        // An exclusive create adopts nothing: any existing entry, including
        // a symlink raced into the window, refuses the destination
        // (ADR-0161). The authoritative check is the `create_new` open.
        Ok(_) if exclusive => {
            return Err(crate::destination_exists(&resolved));
        }
        // The entry's shape decides admission through the one native
        // classifier — never hand-spelled file-type conjuncts per arm.
        Ok(meta) => match native_entry_kind(&meta) {
            NativeEntryKind::Alias => {
                resolved = std::fs::canonicalize(&resolved)?;
            }
            NativeEntryKind::Dir => {
                return Err(Error::storage(format!(
                    "{} is a directory; .rl URIs require a file",
                    resolved.display()
                )));
            }
            NativeEntryKind::Other if shared => {
                return Err(Error::storage(format!(
                    "{} is not a .rl bundle file",
                    resolved.display()
                )));
            }
            NativeEntryKind::File | NativeEntryKind::Other => {}
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if shared {
                return Err(Error::storage(format!(
                    "database not found: {}",
                    resolved.display()
                )));
            }
        }
        Err(e) => return Err(e.into()),
    }
    Ok(resolved)
}

/// The shared-admission open primitive: a read-only, no-follow open of the
/// resolved existing host file. Both the locking read-only open
/// ([`BundleVfs::lock_host`] under [`HostAdmit::Shared`]) and the lock-free
/// peek ([`BundleVfs::open_peek`]) open the host this way.
#[cfg(not(target_arch = "wasm32"))]
fn open_shared_readonly(path: &Path) -> Result<File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    relate_core::file_identity::nofollow(&mut opts);
    NativeVfs::open_checked_existing(path, &opts)
}

/// A zero-length backing — host file or bytes buffer — carries no
/// superblock yet: a writable host open initializes a fresh bundle, and
/// the read-only constructors refuse one.
fn backing_len_is_uninitialized(len: u64) -> bool {
    len == 0
}

impl BundleVfs {
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_or_create(path: impl Into<PathBuf>) -> Result<Self> {
        // Lock the very handle used for initialization, before reading or
        // writing even the first superblock; no host-side .rl sidecar. The
        // handle moves into the backing: it is the exact handle that
        // acquired the lock, never a clone.
        let (_, file) = Self::lock_host(&path.into(), HostAdmit::Create)?;
        let io = BundleIo::Host(file);
        let bundle = if backing_len_is_uninitialized(io.len()?) {
            init_empty(io)?
        } else {
            load_existing(io)?
        };
        Ok(Self::from_parts(bundle))
    }

    /// Whether [`open_or_create`](Self::open_or_create) on `path` would
    /// initialize a fresh bundle: the host file is missing or empty. The
    /// pre-open decision and the open consult the one emptiness fact
    /// ([`backing_len_is_uninitialized`]).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn open_would_initialize(path: &Path) -> Result<bool> {
        match std::fs::metadata(path) {
            Ok(meta) => Ok(backing_len_is_uninitialized(meta.len())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Err(e) => Err(e.into()),
        }
    }

    /// [`open_or_create`](Self::open_or_create) restricted to a destination
    /// this call creates (ADR-0161).
    ///
    /// The host file is created exclusively: an existing entry — including
    /// a symlink raced into the create window, which is never followed —
    /// fails with the typed
    /// [`Error::DestinationExists`](relate_core::Error::DestinationExists)
    /// refusal instead of being adopted. Publish
    /// paths (clone/snapshot/restore) use this so the loser of a create
    /// race never opens or deletes the winner's bundle.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_create_exclusive(path: impl Into<PathBuf>) -> Result<Self> {
        // Lock the very handle used for initialization, before writing even
        // the first superblock; no host-side .rl sidecar. The handle moves
        // into the backing: it is the exact handle that acquired the lock.
        let (_, file) = Self::lock_host(&path.into(), HostAdmit::CreateExclusive)?;
        // An exclusively created file is empty, so initialization always
        // starts from a fresh catalog.
        let bundle = init_empty(BundleIo::Host(file))?;
        Ok(Self::from_parts(bundle))
    }

    /// Shared lock on an existing bundle (ADR-0136). Does not create the host
    /// file. The writable opener still holds `LOCK_EX`, so this fails with
    /// [`Error::Locked`] while a writer has the bundle open.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_read_only(path: impl Into<PathBuf>) -> Result<Self> {
        let (_, file) = Self::lock_host(&path.into(), HostAdmit::Shared)?;
        // The lock rides the handle, which moves into the backing: an error
        // path drops the bundle and closing the descriptor releases the
        // shared lock — the same drop-based release `open_or_create` relies
        // on for its `?` paths.
        Self::open_peeked_read_only(BundleIo::Host(file))
    }

    /// The bytes form of a read-only open (ADR-0835): `bytes` are the exact
    /// contents of a `.rl` single-file bundle, parsed in memory with no
    /// host file and no lock. The same [`load_peek`] validation and
    /// ownership checks run, the same empty-bundle refusal
    /// [`open_read_only`](Self::open_read_only) raises, and every mutating
    /// operation on the returned VFS is refused — the bytes form is
    /// read-only by construction.
    pub(crate) fn open_read_only_bytes(bytes: Box<[u8]>) -> Result<Self> {
        Self::open_peeked_read_only(BundleIo::Bytes(bytes))
    }

    /// The read-only bundle load both read-only constructors share: the
    /// one emptiness refusal ([`backing_len_is_uninitialized`]) and the
    /// peek load — which never truncates, the physical-tail truncation
    /// being the lock-holding, writable `load_existing`'s alone.
    fn open_peeked_read_only(io: BundleIo) -> Result<Self> {
        if backing_len_is_uninitialized(io.len()?) {
            return Err(Error::storage(
                "read-only open requires an existing database",
            ));
        }
        let (bundle, _, _) = load_peek(io)?;
        Ok(Self::from_parts(bundle))
    }

    /// Lock-free read-only peek at an existing bundle (ADR-0165). Unlike
    /// [`open_read_only`](Self::open_read_only) no lock is taken, so a cold
    /// metadata reader can inspect the store beside a live writer. The host
    /// handle is read-only: any write through the returned Vfs fails at the
    /// OS, and the peek load never mutates the file (the physical-tail
    /// truncation belongs to the lock-holding `load_existing` alone).
    /// Returns the selected superblock's `VERSION` and the host file length,
    /// statted once inside the load.
    ///
    /// Beside a live writer the outcome is platform-split. Unix locks are
    /// advisory, so the lock-free load reads beside the writer. On Windows
    /// the writer's lock is mandatory (see [`windows_lock_probe`]), so the
    /// peek fails with the same typed [`Error::Locked`] a locking open
    /// returns (ADR-0136).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn open_peek(path: &Path) -> Result<(Self, u32, u64)> {
        let path = resolve_bundle_path(path, HostAdmit::Shared)?;
        let file = open_shared_readonly(&path)?;
        #[cfg(windows)]
        windows_lock_probe(&file, &path)?;
        let (bundle, version, host_len) = load_peek(BundleIo::Host(file))?;
        Ok((Self::from_parts(bundle), version, host_len))
    }

    /// The one constructor tail: wrap a parsed bundle in its `Inner`. The
    /// moved-in backing is already the exact handle that acquired the
    /// bundle's lock — no clone exists to close (on Windows, closing a
    /// cloned descriptor could otherwise release the original's lock).
    fn from_parts(bundle: Bundle) -> Self {
        Self {
            inner: Arc::new(Inner {
                bundle: Mutex::new(bundle),
            }),
        }
    }

    /// Resolve, open and lock the host file under `admit`. The admit policy
    /// selects the open primitive; the lock is shared for
    /// [`HostAdmit::Shared`] and exclusive otherwise.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn lock_host(path: &Path, admit: HostAdmit) -> Result<(PathBuf, File)> {
        let path = resolve_bundle_path(path, admit)?;
        let file = match admit {
            HostAdmit::Create => NativeVfs::open_regular_file(&path, OpenAdmit::OpenOrCreate)?,
            HostAdmit::CreateExclusive => {
                NativeVfs::open_regular_file(&path, OpenAdmit::CreateExclusive)?
            }
            HostAdmit::Exclusive => NativeVfs::open_regular_file(&path, OpenAdmit::Existing)?,
            HostAdmit::Shared => open_shared_readonly(&path)?,
        };
        let file = take_lock(file, admit.lock_mode(), &path)?;
        // A reset can rename the entry between resolve and lock; prove the
        // locked handle still names `path`. Reset's own preflight
        // (HostAdmit::Exclusive) skips this re-check by design.
        if admit != HostAdmit::Exclusive {
            reject_nested(&path)?;
            NativeVfs::check_identity(&file, &path)?;
        }
        Ok((path, file))
    }
}

/// Windows probe for the lock-free peek ([`BundleVfs::open_peek`]). The
/// writer's bundle lock is one fs4 `LockFileEx` byte-range lock over the
/// whole host file (`[0, u64::MAX)`), and Windows enforces it against every
/// handle but the owner's — same process included — so the peek's first
/// superblock read on its fresh handle fails with `ERROR_LOCK_VIOLATION`
/// (os error 33) while a writer holds the bundle. Probe the lock instead of
/// surfacing that raw I/O error: contention maps to the same typed
/// [`Error::Locked`] a locking open returns (ADR-0136). The probe releases
/// immediately — a diagnostic must never block a writer — so a writer
/// racing in after it still fails the load with a typed `Error::Io`, never
/// a panic. Only Windows needs the probe: Unix locks are advisory, and a
/// `flock` probe there would report contention the lock-free read ignores.
#[cfg(windows)]
#[cfg(not(target_arch = "wasm32"))]
fn windows_lock_probe(file: &File, path: &Path) -> Result<()> {
    super::super::native::lease::probe_lock(file, LockMode::Shared, path)
}
