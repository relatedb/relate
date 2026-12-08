//! The container's backing (ADR-0835): the locked host file, or the
//! in-memory bytes form of a `.rl` bundle. The bytes form compiles on
//! every target (ADR-0836); the host file is native-only.
#[cfg(not(target_arch = "wasm32"))]
use std::fs::File;
#[cfg(not(target_arch = "wasm32"))]
use std::io::{Read, Seek, SeekFrom, Write};

use relate_core::{Error, Result};

#[cfg(not(target_arch = "wasm32"))]
use super::super::host::host_durability_barrier;

/// The container's backing: the locked host file, or the in-memory bytes
/// form (ADR-0835) — the exact contents of a `.rl` bundle opened with no
/// host file, read-only by construction. The variant is the one
/// host-vs-bytes discriminator: page I/O dispatches on it, and every
/// mutating operation on `Bytes` is refused by
/// [`Bundle::writable`](super::Bundle::writable).
pub(super) enum BundleIo {
    #[cfg(not(target_arch = "wasm32"))]
    Host(File),
    Bytes(Box<[u8]>),
}

/// The one refusal text for the bytes form — the in-memory analogue of a
/// read-only host fd's OS-level refusal. [`Bundle::writable`](super::Bundle::writable)'s
/// gate and the backing's own write arms ([`BundleIo::set_len`],
/// [`BundleIo::write_all_at`]) all raise it, so the policy cannot drift
/// by site.
pub(super) const BYTES_BACKING_READ_ONLY: &str =
    "a .rl bundle opened from bytes is read-only by construction";

/// Release the host file's lock at backing drop — native-only, like the
/// variant it guards: the bytes form holds nothing to release.
#[cfg(not(target_arch = "wasm32"))]
impl Drop for BundleIo {
    fn drop(&mut self) {
        // Match NativeLease's final handoff: on macOS closing the locked
        // descriptor alone can briefly leave an immediate reopen contended.
        if let Self::Host(file) = self {
            let _ = fs4::FileExt::unlock(file);
        }
    }
}

impl BundleIo {
    /// Whether this backing accepts mutations: a host file does; the
    /// bytes form never does (ADR-0835) — the one writability fact, read
    /// by [`Bundle::writable`](super::Bundle::writable) and spelled by
    /// this arm with the shared refusal text. On wasm32 the bytes form
    /// is the only backing, so the answer is always the refusal.
    pub(super) fn writable(&self) -> Result<()> {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Host(_) => Ok(()),
            Self::Bytes(_) => Err(Error::storage(BYTES_BACKING_READ_ONLY)),
        }
    }

    pub(super) fn len(&self) -> Result<u64> {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Host(file) => Ok(file.metadata()?.len()),
            Self::Bytes(bytes) => Ok(bytes.len() as u64),
        }
    }

    /// Grow the host file. Only the writable host constructors call this;
    /// the bytes form is opened, never created.
    #[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
    pub(super) fn set_len(&mut self, len: u64) -> Result<()> {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Host(file) => file.set_len(len).map_err(Into::into),
            Self::Bytes(_) => Err(Error::storage(BYTES_BACKING_READ_ONLY)),
        }
    }

    /// The cheapest correct durability barrier (ADR-0077). Nothing backs
    /// the bytes form, so its barrier is the no-op it truly is.
    pub(super) fn durability_barrier(&self) -> Result<()> {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Host(file) => host_durability_barrier(file),
            Self::Bytes(_) => Ok(()),
        }
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(super) fn host(&self) -> &File {
        match self {
            Self::Host(file) => file,
            Self::Bytes(_) => panic!("host fixtures are host-only"),
        }
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(super) fn host_mut(&mut self) -> &mut File {
        match self {
            Self::Host(file) => file,
            Self::Bytes(_) => panic!("fault injection is host-only"),
        }
    }

    /// Read `buf` at `pos` — the one offset-read primitive every backing
    /// arm implements (`read_page` and the short-bundle magic probe both
    /// route through it). The bytes arm resolves one window: the offset
    /// conversion, the end arithmetic, and the bounds check all fail as
    /// the same `eof`.
    pub(super) fn read_exact_at(&mut self, pos: u64, buf: &mut [u8]) -> Result<()> {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Host(file) => {
                file.seek(SeekFrom::Start(pos))?;
                file.read_exact(buf).map_err(Into::into)
            }
            Self::Bytes(bytes) => {
                let eof = || {
                    Error::from(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "eof",
                    ))
                };
                let start = usize::try_from(pos).map_err(|_| eof())?;
                let end = start.checked_add(buf.len()).ok_or_else(eof)?;
                let slice = bytes.get(start..end).ok_or_else(eof)?;
                buf.copy_from_slice(slice);
                Ok(())
            }
        }
    }

    /// Write `data` at `pos` — the offset-write twin of
    /// [`read_exact_at`](Self::read_exact_at).
    #[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
    pub(super) fn write_all_at(&mut self, pos: u64, data: &[u8]) -> Result<()> {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::Host(file) => {
                file.seek(SeekFrom::Start(pos))?;
                file.write_all(data).map_err(Into::into)
            }
            Self::Bytes(_) => Err(Error::storage(BYTES_BACKING_READ_ONLY)),
        }
    }
}
