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
use super::super::native::lease::{existing_entry_or_not_found, take_lock, LockMode, OpenAdmit};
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
    /// Exclusive lock of an existing regular file, read-write (ADR-0890):
    /// a missing entry — parent or file — is the typed
    /// store-not-found refusal, never a create. The writable twin of
    /// [`HostAdmit::Shared`]'s existence requirements.
    Existing,
}

/// The final entry's requirement, one typed three-way fact: any entry
/// is fine, no entry may exist (ADR-0161's exclusive create), or an
/// entry must exist — carrying the refusal a miss earns, so a dead
/// refusal is unrepresentable. Its one `admit` dispatch answers both
/// the parent's and the entry's stat, so the requirement is asked once
/// per site instead of re-discriminated per branch.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy)]
enum EntryRequirement {
    Optional,
    Forbidden,
    Required(fn(&Path) -> Result<Error>),
}

#[cfg(not(target_arch = "wasm32"))]
impl EntryRequirement {
    /// The requirement's answer for one stat of `path`: `Ok(Some(meta))`
    /// when the entry is present and admitted, `Ok(None)` when it is
    /// absent and acceptable, and the policy's typed refusal otherwise.
    /// A stat failure other than `NotFound` is never a missing entry —
    /// it propagates as itself.
    fn admit(
        self,
        stat: std::io::Result<std::fs::Metadata>,
        path: &Path,
    ) -> Result<Option<std::fs::Metadata>> {
        match (self, stat) {
            (EntryRequirement::Forbidden, Ok(_)) => Err(crate::destination_exists(path)),
            (_, Ok(meta)) => Ok(Some(meta)),
            (EntryRequirement::Required(refusal), Err(e))
                if e.kind() == std::io::ErrorKind::NotFound =>
            {
                Err(refusal(path)?)
            }
            (_, Err(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            (_, Err(e)) => Err(e.into()),
        }
    }
}

/// How the host file is opened under a policy — and, derived from it,
/// the OS lock the policy takes: readers shared, every writer/owner
/// exclusive.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy)]
enum OpenSelector {
    /// The read-only, no-follow open of an existing regular file.
    SharedReadOnly,
    /// A regular-file open under the given admit policy.
    Regular(OpenAdmit),
}

#[cfg(not(target_arch = "wasm32"))]
impl OpenSelector {
    /// The OS lock this open takes.
    fn lock_mode(self) -> LockMode {
        match self {
            OpenSelector::SharedReadOnly => LockMode::Shared,
            OpenSelector::Regular(_) => LockMode::Exclusive,
        }
    }
}

/// One admit policy's whole admission, decided once: the resolution
/// and the lock read these fields instead of re-deriving subsets of the
/// [`HostAdmit`] vocabulary per site.
#[cfg(not(target_arch = "wasm32"))]
struct HostAdmission {
    /// Create the parent directory chain.
    creates_parent: bool,
    /// What the final entry must be.
    entry: EntryRequirement,
    /// Run the nested-owner guard (every policy but the reset
    /// preflight's).
    checks_nested: bool,
    /// The open the policy performs.
    open: OpenSelector,
}

#[cfg(not(target_arch = "wasm32"))]
impl HostAdmit {
    /// The policy's one exhaustive admission record — the only `match`
    /// over this vocabulary, each arm the whole admission it is.
    fn admission(self) -> HostAdmission {
        match self {
            HostAdmit::Create => HostAdmission {
                creates_parent: true,
                entry: EntryRequirement::Optional,
                checks_nested: true,
                open: OpenSelector::Regular(OpenAdmit::OpenOrCreate),
            },
            HostAdmit::CreateExclusive => HostAdmission {
                creates_parent: true,
                entry: EntryRequirement::Forbidden,
                checks_nested: true,
                open: OpenSelector::Regular(OpenAdmit::CreateExclusive),
            },
            // The reset preflight skips the nested-owner guard by design.
            HostAdmit::Exclusive => HostAdmission {
                creates_parent: false,
                entry: EntryRequirement::Optional,
                checks_nested: false,
                open: OpenSelector::Regular(OpenAdmit::Existing),
            },
            HostAdmit::Shared => HostAdmission {
                creates_parent: false,
                entry: EntryRequirement::Required(|path| Ok(crate::missing_database(path))),
                checks_nested: true,
                open: OpenSelector::SharedReadOnly,
            },
            // ADR-0890's existing-only admit: the read-write twin of
            // `Shared`, refusing a miss with the typed store-not-found.
            HostAdmit::Existing => HostAdmission {
                creates_parent: false,
                entry: EntryRequirement::Required(|path| Ok(crate::store_not_found(path))),
                checks_nested: true,
                open: OpenSelector::Regular(OpenAdmit::Existing),
            },
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn resolve_bundle_path(path: &Path, admit: HostAdmit) -> Result<PathBuf> {
    let policy = admit.admission();
    if policy.checks_nested {
        reject_nested(path)?;
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if policy.creates_parent {
        NativeVfs::create_private_dir_all(parent)?;
    } else {
        // The parent must satisfy the same entry requirement the final
        // entry will (an existing-only admit needs a real parent too).
        policy.entry.admit(std::fs::metadata(parent), path)?;
    }
    let parent = std::fs::canonicalize(parent)?;
    let name = path
        .file_name()
        .ok_or_else(|| Error::storage("bundle path has no file name"))?;
    let mut resolved = parent.join(name);
    match policy
        .entry
        .admit(std::fs::symlink_metadata(&resolved), &resolved)?
    {
        // A missing entry the policy accepts (create arms only).
        None => {}
        // The entry's shape decides admission through the one native
        // classifier — never hand-spelled file-type conjuncts per arm.
        Some(meta) => match native_entry_kind(&meta) {
            NativeEntryKind::Alias => {
                resolved = std::fs::canonicalize(&resolved)?;
            }
            NativeEntryKind::Dir => {
                return Err(Error::storage(format!(
                    "{} is a directory; .rl URIs require a file",
                    resolved.display()
                )));
            }
            NativeEntryKind::Other if matches!(policy.entry, EntryRequirement::Required(_)) => {
                return Err(Error::storage(format!(
                    "{} is not a .rl bundle file",
                    resolved.display()
                )));
            }
            NativeEntryKind::File | NativeEntryKind::Other => {}
        },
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

    /// A writable open of an existing bundle, never a create
    /// (ADR-0890): the host file is opened read-write without a create
    /// and under the exclusive lock, so a missing store refuses with the
    /// typed
    /// [`Error::StoreNotFound`](relate_core::Error::StoreNotFound)
    /// — a store deleted between the caller's own check and this open
    /// fails here instead of being recreated empty. A zero-length host
    /// file reaches the load's own invalid-store-file refusal (the
    /// missing-magic error every present-but-wrong content raises); it
    /// is never initialised as a fresh store.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_existing(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let (_, file) = Self::lock_host(&path, HostAdmit::Existing)?;
        let bundle = load_existing(BundleIo::Host(file))?;
        Ok(Self::from_parts(bundle))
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
        let policy = admit.admission();
        let path = resolve_bundle_path(path, admit)?;
        let opened = match policy.open {
            OpenSelector::SharedReadOnly => open_shared_readonly(&path),
            OpenSelector::Regular(open) => NativeVfs::open_regular_file(&path, open),
        };
        // A host deleted between the resolution above and this open is
        // the requirement's own refusal, never an adopt-or-create: the
        // same metadata arbitration the exclusive create uses to
        // separate a raced-away entry from a real I/O failure
        // (ADR-0161, ADR-0890).
        let file = match opened {
            Ok(file) => file,
            Err(err) => {
                if let EntryRequirement::Required(refusal) = policy.entry {
                    return Err(existing_entry_or_not_found(err, &path, &path, refusal)?);
                }
                return Err(err);
            }
        };
        let file = take_lock(file, policy.open.lock_mode(), &path)?;
        // A reset can rename the entry between resolve and lock; prove the
        // locked handle still names `path`. Reset's own preflight skips
        // this re-check by design (`checks_nested` is false there).
        if policy.checks_nested {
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
