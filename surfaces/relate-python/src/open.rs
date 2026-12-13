//! The store-opening concern of the `Database` class: the reopen source
//! a handle carries ([`Origin`]), the one source-shape value an open
//! hands in ([`OpenSource`]), the bundle grammars' argument rule
//! ([`bundle_bytes_from_py`]), and the one off-GIL construction path
//! both public constructors share — extracted beside `errors.rs` so the
//! root module stays the pyclass surface.

use pyo3::prelude::*;
use relate::{
    Connection as RelateConnection, Database as RelateDatabase, Error as RelateError, OpenMode,
    OpenOptions,
};

use crate::errors::relate_err_to_py;
use crate::{Database, EngineHandles};

/// The reopen source a [`Database`] carries, with everything `reset()`
/// needs to repeat the open it was constructed with: the path form holds
/// the path and its open request; the bytes form (ADR-0835) holds
/// nothing — the ephemeral open releases its source once the load
/// completes, so the one typed refusal in `reset` is the whole answer.
/// The `Path` variant dwarfs `BundleBytes` (an [`OpenOptions`] beside
/// the path) — the handle is a heap-allocated pyclass and the one clone
/// per `reset` is trivial, so the size trade is taken deliberately
/// (clippy's `large_enum_variant`).
#[allow(clippy::large_enum_variant)]
#[derive(Clone)]
pub(super) enum Origin {
    Path { path: String, options: OpenOptions },
    BundleBytes,
}

/// The one source-shape value an open hands in: the engine open to run,
/// the mode it opens with, and the [`Origin`] the handle carries all
/// derive from it inside [`Database::open_constructed`], so the open
/// action and the reopen request cannot disagree (ADR-0835's two
/// grammars, one spelling each).
pub(super) enum OpenSource {
    Path { path: String, read_only: bool },
    BundleBytes { bytes: Vec<u8> },
}

impl OpenSource {
    /// The mode this source's own grammar opens with: a path's
    /// read-only/writable choice, the bytes form's ephemeral shape.
    fn open_mode(&self) -> OpenMode {
        match self {
            OpenSource::Path {
                read_only: true, ..
            } => OpenMode::ReadOnly,
            OpenSource::Path {
                read_only: false, ..
            } => OpenMode::Writable,
            OpenSource::BundleBytes { .. } => OpenMode::Ephemeral,
        }
    }

    /// The reopen request the opened handle carries.
    fn origin(&self, options: OpenOptions) -> Origin {
        match self {
            OpenSource::Path { path, .. } => Origin::Path {
                path: path.clone(),
                options,
            },
            OpenSource::BundleBytes { .. } => Origin::BundleBytes,
        }
    }

    /// The engine open itself — the bytes form's read-only mode comes
    /// from the engine primitive (ADR-0835), whatever the caller asked.
    fn open(self, options: OpenOptions) -> Result<RelateDatabase, RelateError> {
        match self {
            OpenSource::Path { path, .. } => RelateDatabase::open_with(&path, options),
            OpenSource::BundleBytes { bytes } => RelateDatabase::open_bundle_bytes(&bytes, options),
        }
    }
}

/// The bundle grammars' one argument rule (ADR-0835): the shared
/// bytes-like extraction — `bytes` or `bytearray`, the two forms a
/// fetched `.rl` bundle body arrives in — taken owned, because the open
/// hand-off carries the buffer off the GIL where no Python object may
/// be borrowed; anything else is refused with a `TypeError` naming what
/// a bundle's bytes are and never reaches the engine.
pub(super) fn bundle_bytes_from_py(data: &Bound<'_, PyAny>) -> PyResult<Vec<u8>> {
    crate::convert::py_bytes_like(data)
        .map(std::borrow::Cow::into_owned)
        .ok_or_else(|| {
            pyo3::exceptions::PyTypeError::new_err(
                "bundle data must be bytes or bytearray: the exact contents of a .rl bundle file",
            )
        })
}

impl Database {
    /// The off-GIL store open behind `open_constructed` and `reset` — the
    /// sibling of `run_engine_off_gil` and `checkpoint_of`: one spelling
    /// of the detach + open + connect + pair-assembly hand-off, with the
    /// caller's own open action (a path open or a bundle-bytes open) —
    /// the one place the handle pair is ever built, never one handle
    /// without the other. The open loads the whole store, so it must not
    /// hold the GIL (GH #1017); the handles carry no Python state, and
    /// `detach` runs on the calling thread, so the owner-thread record
    /// the callers keep is this same thread's id.
    pub(super) fn open_handles_off_gil(
        py: Python<'_>,
        open: impl FnOnce() -> Result<RelateDatabase, RelateError> + Send,
        connect: impl FnOnce(&RelateDatabase) -> Result<RelateConnection, RelateError> + Send,
    ) -> PyResult<EngineHandles> {
        super::off_gil(py, move || {
            let db = open()?;
            let conn = connect(&db)?;
            Ok::<_, RelateError>(EngineHandles {
                db,
                cancel: conn.cancel_handle(),
                conn: std::sync::Mutex::new(conn),
            })
        })
    }

    /// Test seam: assemble the handle around an engine pair a test opened
    /// itself (a VFS fixture), with the same owner-thread record the open
    /// path keeps, so the handle has the one construction body.
    #[cfg(test)]
    pub(super) fn from_engine_handles(engine: EngineHandles, origin: Origin) -> Self {
        Self::assemble(engine, origin)
    }

    /// The one open-construction path both public constructors share —
    /// `new` (a path open) and `open_bytes` (the bundle-bytes open,
    /// ADR-0835): the source arrives as one value ([`OpenSource`]), the
    /// preview keyword resolves once, here at the Python boundary
    /// (ADR-0719), the open runs off the GIL, and the handle assembly —
    /// origin, owner thread — has one home.
    pub(super) fn open_constructed(
        py: Python<'_>,
        preview: Option<String>,
        namespace: &str,
        source: OpenSource,
    ) -> PyResult<Self> {
        let options = OpenOptions {
            preview: relate::PreviewFeatures::parse_optional("preview", preview.as_deref())
                .map_err(|e| relate_err_to_py(py, &e))?,
            ..OpenOptions::with_mode(source.open_mode())
        };
        let open_options = options.clone();
        let origin = source.origin(options);
        let engine = Self::open_handles_off_gil(
            py,
            move || source.open(open_options),
            |db: &RelateDatabase| db.connect_namespace(namespace),
        )?;
        Ok(Self::assemble(engine, origin))
    }

    fn assemble(engine: EngineHandles, origin: Origin) -> Self {
        Database {
            engine: Some(engine),
            origin,
            owner: std::thread::current().id(),
        }
    }
}
