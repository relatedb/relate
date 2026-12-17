//! The container's backing (ADR-0835): read-only backings (`ReadOnlyIo`),
//! the native writable host file (`WritableHostFile`), and `BundleAccess`.
#[cfg(not(target_arch = "wasm32"))]
use std::fs::File;
#[cfg(not(target_arch = "wasm32"))]
use std::io::{Read, Seek, SeekFrom, Write};

use relate_core::{Error, Result};

#[cfg(not(target_arch = "wasm32"))]
use super::super::host::host_durability_barrier;
#[cfg(not(target_arch = "wasm32"))]
use super::Extent;
use super::{PAGE, PAGE_U64};

pub(super) const BYTES_BACKING_READ_ONLY: &str =
    "a .rl bundle opened from bytes is read-only by construction";

#[cfg(not(target_arch = "wasm32"))]
pub(super) const HOST_BACKING_READ_ONLY: &str = "a read-only .rl bundle cannot be modified";

#[cfg(not(target_arch = "wasm32"))]
const PUBLICATION_FAILED_MSG: &str =
    ".rl publication failed; reopen to select the durable generation";

#[cfg(not(target_arch = "wasm32"))]
pub(super) struct LockedHostFile(File);

#[cfg(not(target_arch = "wasm32"))]
impl Drop for LockedHostFile {
    fn drop(&mut self) {
        let _ = fs4::FileExt::unlock(&self.0);
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl LockedHostFile {
    pub(super) fn new(file: File) -> Self {
        Self(file)
    }

    fn file(&self) -> &File {
        &self.0
    }

    fn file_mut(&mut self) -> &mut File {
        &mut self.0
    }
}

pub(super) enum ReadOnlyIo {
    #[cfg(not(target_arch = "wasm32"))]
    HostLocked(LockedHostFile),
    #[cfg(not(target_arch = "wasm32"))]
    HostPeek(File),
    Bytes(Box<[u8]>),
}

impl ReadOnlyIo {
    pub(super) fn read_only_error(&self) -> Error {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::HostLocked(_) | Self::HostPeek(_) => Error::storage(HOST_BACKING_READ_ONLY),
            Self::Bytes(_) => Error::storage(BYTES_BACKING_READ_ONLY),
        }
    }

    pub(super) fn len(&self) -> Result<u64> {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::HostLocked(file) => Ok(file.file().metadata()?.len()),
            #[cfg(not(target_arch = "wasm32"))]
            Self::HostPeek(file) => Ok(file.metadata()?.len()),
            Self::Bytes(bytes) => Ok(bytes.len() as u64),
        }
    }

    pub(super) fn read_exact_at(&mut self, pos: u64, buf: &mut [u8]) -> Result<()> {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::HostLocked(file) => {
                let f = file.file_mut();
                f.seek(SeekFrom::Start(pos))?;
                f.read_exact(buf).map_err(Into::into)
            }
            #[cfg(not(target_arch = "wasm32"))]
            Self::HostPeek(file) => {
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

    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(super) fn host(&self) -> &File {
        match self {
            Self::HostLocked(file) => file.file(),
            Self::HostPeek(file) => file,
            Self::Bytes(_) => panic!("host fixtures are host-only"),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) struct WritableHostFile(LockedHostFile);

#[cfg(not(target_arch = "wasm32"))]
impl WritableHostFile {
    pub(super) fn new(file: File) -> Self {
        Self(LockedHostFile::new(file))
    }

    pub(super) fn len(&self) -> Result<u64> {
        Ok(self.0.file().metadata()?.len())
    }

    pub(super) fn set_len(&mut self, len: u64) -> Result<()> {
        self.0.file_mut().set_len(len).map_err(Into::into)
    }

    pub(super) fn durability_barrier(&self) -> Result<()> {
        host_durability_barrier(self.0.file())
    }

    pub(super) fn read_exact_at(&mut self, pos: u64, buf: &mut [u8]) -> Result<()> {
        let f = self.0.file_mut();
        f.seek(SeekFrom::Start(pos))?;
        f.read_exact(buf).map_err(Into::into)
    }

    pub(super) fn write_all_at(&mut self, pos: u64, data: &[u8]) -> Result<()> {
        let f = self.0.file_mut();
        f.seek(SeekFrom::Start(pos))?;
        f.write_all(data).map_err(Into::into)
    }

    pub(super) fn write_page(&mut self, page: u32, data: &[u8; PAGE]) -> Result<()> {
        self.write_all_at(u64::from(page) * PAGE_U64, data)
    }

    #[cfg(test)]
    pub(super) fn host(&self) -> &File {
        self.0.file()
    }

    #[cfg(test)]
    pub(super) fn host_mut(&mut self) -> &mut File {
        self.0.file_mut()
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DirtyState {
    Clean,
    Dirty,
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) struct WritableState {
    pub(super) dirty: DirtyState,
    pub(super) selected: Vec<Extent>,
    pub(super) retired: Vec<Extent>,
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) enum WritePhase {
    Live(WritableState),
    Failed,
}

pub(super) enum BundleAccess {
    ReadOnly(ReadOnlyIo),
    #[cfg(not(target_arch = "wasm32"))]
    Writable {
        file: WritableHostFile,
        phase: WritePhase,
    },
}

impl BundleAccess {
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn writable(file: WritableHostFile) -> Self {
        Self::Writable {
            file,
            phase: WritePhase::Live(WritableState {
                dirty: DirtyState::Clean,
                selected: Vec::new(),
                retired: Vec::new(),
            }),
        }
    }

    pub(super) fn len(&self) -> Result<u64> {
        match self {
            Self::ReadOnly(ro) => ro.len(),
            #[cfg(not(target_arch = "wasm32"))]
            Self::Writable { file, .. } => file.len(),
        }
    }

    pub(super) fn read_exact_at(&mut self, pos: u64, buf: &mut [u8]) -> Result<()> {
        match self {
            Self::ReadOnly(ro) => ro.read_exact_at(pos, buf),
            #[cfg(not(target_arch = "wasm32"))]
            Self::Writable { file, .. } => file.read_exact_at(pos, buf),
        }
    }

    pub(super) fn read_page(&mut self, page: u32) -> Result<[u8; PAGE]> {
        let mut buf = [0u8; PAGE];
        self.read_exact_at(u64::from(page) * PAGE_U64, &mut buf)?;
        Ok(buf)
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) fn check_writable(&self) -> Result<()> {
        match self {
            Self::ReadOnly(ro) => Err(ro.read_only_error()),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn writable_mut(&mut self) -> Result<(&mut WritableHostFile, &mut WritableState)> {
        match self {
            Self::ReadOnly(ro) => Err(ro.read_only_error()),
            Self::Writable {
                file,
                phase: WritePhase::Live(state),
            } => Ok((file, state)),
            Self::Writable {
                phase: WritePhase::Failed,
                ..
            } => Err(Error::storage(PUBLICATION_FAILED_MSG)),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn check_writable(&mut self) -> Result<()> {
        self.writable_mut().map(|_| ())
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn is_selected(&self, page: u32, count: u32) -> bool {
        let end = u64::from(page) + u64::from(count);
        match self {
            Self::Writable {
                phase: WritePhase::Live(state),
                ..
            } => state.selected.iter().any(|e| {
                u64::from(page) < u64::from(e.page) + u64::from(e.count) && u64::from(e.page) < end
            }),
            Self::ReadOnly(_)
            | Self::Writable {
                phase: WritePhase::Failed,
                ..
            } => false,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn fail_publication(&mut self) -> Result<()> {
        match self {
            Self::Writable { phase, .. } => {
                *phase = WritePhase::Failed;
                Ok(())
            }
            Self::ReadOnly(ro) => Err(ro.read_only_error()),
        }
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(super) fn host(&self) -> &File {
        match self {
            Self::ReadOnly(ro) => ro.host(),
            Self::Writable { file, .. } => file.host(),
        }
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(super) fn replace_writable_file(&mut self, next: File) -> Result<()> {
        match self {
            Self::Writable { file, .. } => {
                *file = WritableHostFile::new(next);
                Ok(())
            }
            Self::ReadOnly(ro) => Err(ro.read_only_error()),
        }
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(super) fn is_publication_failed(&self) -> bool {
        matches!(
            self,
            Self::Writable {
                phase: WritePhase::Failed,
                ..
            }
        )
    }
}
