//! The exported JavaScript surface: `wasm-bindgen` wrappers around
//! `relate::Database` — compiled for wasm32 only, re-exported from the
//! crate root. The OPFS core it opens through lives in `super::opfs`,
//! which compiles on every target for its native unit tests.

use std::sync::Arc;

use js_sys::JsString;
use relate::{
    classify_wire, error_envelope, execute_wire_with_options, run_script_wire, CloneOptions,
    Connection, Database, OpenMode, OpenOptions, PreviewFeatures,
};
use relate_formatter::recording;
use relate_storage::Vfs;
use wasm_bindgen::prelude::*;

use crate::open_options::JsOpenOptions;
use crate::opfs::OpfsVfs;

#[wasm_bindgen(start)]
pub fn __start() {
    console_error_panic_hook::set_once();
}

/// Opaque handle to a Relate database with one connection.
///
/// `new` is in-memory. [`RelateDb::open`] is an OPFS database (ADR-0145).
#[wasm_bindgen]
pub struct RelateDb {
    // Drop the connection, then the database (so its checkpoint still sees the
    // VFS), then the backing VFS (so sync access handles close last).
    conn: Connection,
    db: Database,
    backing: Backing,
    // The open request this handle was constructed with — the mode and
    // the typed preview opt-in (ADR-0719), the only preview source a
    // wasm host has, since there is no process environment. A reset
    // reuses it: the fresh store keeps the dialect the page asked for,
    // never silently narrows it.
    options: OpenOptions,
}

/// The handle's backing store — the typed fact [`RelateDb::reset`]
/// branches on, so "no OPFS" never means two things: an in-memory
/// database by construction, a live OPFS store, or a FAILED OPFS
/// reset parked read-only, where every later write fails closed with
/// the read-only refusal instead of silently landing in a memory
/// store the caller cannot see.
#[derive(Clone)]
enum Backing {
    /// An in-memory database by construction: `new` (writable) or
    /// `openBundle` (an ephemeral read-only view — its `reset` refuses
    /// through the read-only guard, not the Memory arm).
    Memory,
    /// A live OPFS store: `open`, or `cloneBundle` (the store the clone
    /// published, opened writable in the codec it carries).
    Opfs(Arc<OpfsVfs>),
    /// An OPFS reset failed: the handle is parked on a read-only memory
    /// database, and the failure was reported.
    FailedReset,
}

#[wasm_bindgen]
impl RelateDb {
    /// `readOnly` loads once and refuses writes (ADR-0136). Omit it, or pass
    /// false, to keep the writable open. `new RelateDb()` stays writable.
    /// `preview` is the typed preview opt-in (ADR-0719, ADR-0931) — a comma-separated
    /// feature-name list, the same grammar as the CLI's `--preview`; the
    /// only opt-in source a wasm host has, unioned at the open with the
    /// store's own `relate.yaml`. An unrecognized preview feature name is
    /// ignored with a `console.warn` naming the known features while valid
    /// names in the same list still take effect.
    /// `options` is a plain object of the engine knobs that are environment
    /// variables elsewhere (`maxTraversalDepth`, `expressionMemoryLimit`,
    /// `expressionMemoBudget`, `logicalGraphSizeLimit`,
    /// `concurrentLogicalWorkspaceLimit`, `safeMode`); an unknown key or a
    /// value the engine refuses fails the construction.
    #[wasm_bindgen(constructor)]
    pub fn new(
        read_only: Option<bool>,
        preview: Option<String>,
        options: Option<JsValue>,
    ) -> Result<RelateDb, JsError> {
        let request = open_options(read_only, preview, options)?;
        let opened = memory_db(request.options.clone())?;
        Ok(Self::from_opened(opened, Backing::Memory, request))
    }

    /// Open `opfs://<name>` in a dedicated worker (ADR-0145).
    ///
    /// `<name>` is one segment of 1–64 characters from `[A-Za-z0-9_-]`.
    /// On the page thread this rejects before touching OPFS. `readOnly`
    /// loads once and refuses writes (ADR-0136); omit it to stay writable.
    /// `preview` is the typed preview opt-in (ADR-0719, ADR-0931) — the same grammar
    /// as the constructor's, the only opt-in source a wasm host has,
    /// unioned at the open with the store's own `relate.yaml`. `options` is
    /// the constructor's engine-knob object.
    pub async fn open(
        uri: &str,
        read_only: Option<bool>,
        preview: Option<String>,
        options: Option<JsValue>,
    ) -> Result<RelateDb, JsError> {
        let (request, vfs) = prepared_opfs(uri, read_only, preview, options).await?;
        let opened = opfs_db(&vfs, request.options.clone()).map_err(to_js_err)?;
        Ok(Self::from_opened(opened, Backing::Opfs(vfs), request))
    }

    /// Open the store a `.rl` bundle's bytes carry, as an ephemeral
    /// read-only view (ADR-0835, ADR-0836): `bytes` are the exact
    /// contents of a `.rl` single-file bundle — the host owns the
    /// `fetch()` that produced them — parsed in memory with no OPFS pool
    /// and no filesystem touch. The handle is read-only by construction:
    /// writes and `reset` refuse with the read-only refusal, exactly
    /// like a `readOnly` open. `preview` and `options` are the
    /// constructor's. A wasm32 build decodes bundles whose checkpoint is
    /// JSON or Markdown, or none yet; a Parquet-checkpoint bundle — the
    /// native default codec — refuses with the engine's
    /// codec-unavailable error, so browser-bound bundles publish with
    /// `relate clone --to-snapshot-format json`.
    #[wasm_bindgen(js_name = openBundle)]
    pub fn open_bundle(
        bytes: &[u8],
        preview: Option<String>,
        options: Option<JsValue>,
    ) -> Result<RelateDb, JsError> {
        let request = open_options(None, preview, options)?;
        let opened = bundle_db(bytes, request.options.clone())?;
        Ok(Self::from_opened(opened, Backing::Memory, request))
    }

    /// Clone the store a `.rl` bundle's bytes carry into a writable OPFS
    /// store at `uri` (ADR-0836), and return its handle: the host owns
    /// the `fetch()`, the engine materializes the store — `bytes` are
    /// validated and the destination pool must be empty, so a name that
    /// already holds a store refuses with `clone destination already
    /// exists` and is left untouched. `preview` and `options` are the
    /// constructor's and ride the returned handle. Runs in a dedicated
    /// worker like [`Self::open`]. The bundle's checkpoint codec is
    /// kept; a wasm32 build decodes a JSON or Markdown checkpoint (or
    /// none yet), and a Parquet checkpoint refuses with the
    /// codec-unavailable error.
    #[wasm_bindgen(js_name = cloneBundle)]
    pub async fn clone_bundle(
        bytes: &[u8],
        uri: &str,
        preview: Option<String>,
        options: Option<JsValue>,
    ) -> Result<RelateDb, JsError> {
        let (request, vfs) = prepared_opfs(uri, None, preview, options).await?;
        Self::clone_into_prepared(bytes, &vfs, request)
    }

    /// Run one statement (`relate::execute_wire_with_options`, ADR-0816):
    /// its wire envelope. `options` is an optional object; `{ readOnly:
    /// true }` runs this statement under the read access mode on a
    /// writable handle — a statement that would write is refused as an
    /// `error` in the envelope with no stats, and the handle's mode is
    /// unchanged afterwards. An unknown key or wrong type is an `error`
    /// envelope too, and the statement does not run. `query` and
    /// `paramsJson` must be well-formed UTF-16 — the boundary rule
    /// `wire_string` enforces.
    pub fn execute(
        &mut self,
        query: JsString,
        params_json: Option<JsString>,
        options: Option<JsValue>,
    ) -> String {
        match self.execute_inner(query, params_json, options) {
            Ok(envelope) => envelope,
            Err(message) => error_envelope(&message).to_string(),
        }
    }

    /// Bound each following statement to `ms` milliseconds (ADR-0815): past
    /// it the statement ends with the `TimedOut` envelope and the database
    /// stays usable. `0` or `undefined` clears the bound. The deadline is
    /// checked as the executor works, so a statement ends at its next poll,
    /// not mid-instruction.
    #[wasm_bindgen(js_name = setStatementTimeout)]
    pub fn set_statement_timeout(&mut self, ms: Option<f64>) -> Result<(), JsError> {
        let limit = statement_timeout(ms)?;
        self.conn.set_statement_timeout(limit);
        Ok(())
    }

    /// Register the host's cancel flag (ADR-0870): `signal` is an
    /// `Int32Array` over a `SharedArrayBuffer` whose element `0` the page
    /// sets (`Atomics.store(signal, 0, 1)`) to end the running statement
    /// with the `query cancelled` error; the database stays usable. The
    /// engine only reads the flag, so the host clears it
    /// (`Atomics.store(signal, 0, 0)`) once `execute` has settled. `null`
    /// or `undefined` clears the registration. A value that is not an
    /// `Int32Array` over a `SharedArrayBuffer` is refused. The flag is
    /// checked as the executor works, so a statement ends at its next
    /// poll, not mid-instruction.
    #[wasm_bindgen(js_name = setCancelSignal)]
    pub fn set_cancel_signal(&mut self, signal: Option<js_sys::Int32Array>) -> Result<(), JsError> {
        let signal = signal.map(cancel_signal).transpose()?;
        self.conn.set_cancel_signal(signal);
        Ok(())
    }

    /// Classify one statement without executing it (`relate::classify_wire`,
    /// ADR-0773): the wire envelope of the statement **as sent** — no
    /// columns or rows, the structured plan and the plan-time
    /// notifications, plus `queryType` (the plan-derived classification) and
    /// `writeRouted` (the conservative write-routing flag, ADR-0937) that the
    /// envelope carries only here. A caller-typed `PROFILE`
    /// classifies as the statement it wraps and never runs; a syntax
    /// error echoes the caller's own statement, caret included, exactly
    /// as `execute` reports it. `query` and `paramsJson` follow the
    /// well-formedness rule `wire_string` enforces, with the same
    /// `error` envelope refusal.
    pub fn classify(&mut self, query: JsString, params_json: Option<JsString>) -> String {
        match self.classify_inner(query, params_json) {
            Ok(envelope) => envelope,
            Err(message) => error_envelope(&message).to_string(),
        }
    }

    /// Run a script of one or more statements (`relate::run_script_wire`,
    /// ADR-0131): one envelope per statement run, stopping after the first
    /// error; none for a blank or comment-only script. `script` and
    /// `paramsJson` follow the well-formedness rule `wire_string`
    /// enforces — a refusal is one `error` envelope and nothing runs,
    /// the undecodable params precedent.
    #[wasm_bindgen(js_name = executeScript)]
    pub fn execute_script(
        &mut self,
        script: JsString,
        params_json: Option<JsString>,
    ) -> Vec<String> {
        match self.execute_script_inner(script, params_json) {
            Ok(envelopes) => envelopes,
            Err(message) => vec![error_envelope(&message).to_string()],
        }
    }

    /// Start an explicit transaction (ADR-0028, ADR-0775). Every
    /// `execute` / `executeScript` statement until the end runs inside
    /// it on the handle's one connection: reads see the pinned snapshot
    /// plus the transaction's own writes, per-statement stats are
    /// unchanged, and nothing is durable until [`Self::commit`]. Nested
    /// `begin` throws `already in a transaction`. `BEGIN` as Cypher is
    /// a parse error (ADR-0028 §8) — this method is the surface.
    pub fn begin(&mut self) -> Result<(), JsError> {
        self.conn.begin().map_err(to_js_err)
    }

    /// Durably commit the explicit transaction and return its bookmark
    /// (ADR-0502 §7): the engine's commit sequence spelled `relate:<n>`
    /// (ADR-0310), monotonic per store — or `undefined` when the
    /// transaction committed nothing (it wrote nothing): no bookmark is
    /// fabricated for a commit that crossed no WAL boundary. Throws `no
    /// transaction` when none is open, and `transaction failed; rollback
    /// required` when a statement error failed it.
    pub fn commit(&mut self) -> Result<Option<String>, JsError> {
        self.conn.commit().map_err(to_js_err)
    }

    /// Discard the explicit transaction's writes (ADR-0028): nothing is
    /// appended. Throws `no transaction` when none is open. Connection
    /// drop — including [`Self::reset`] — is the implicit rollback, so
    /// an open transaction is never checkpointed.
    pub fn rollback(&mut self) -> Result<(), JsError> {
        self.conn.rollback().map_err(to_js_err)
    }

    /// Reset to a fresh, empty store of the same backing, keeping the
    /// handle's own open request (ADR-0719: a reset never silently
    /// narrows the dialect). One dispatch on the typed backing: a parked
    /// failed reset and a handle opened read-only both refuse.
    pub fn reset(&mut self) -> Result<(), JsError> {
        match self.backing.clone() {
            Backing::FailedReset => Err(read_only_refusal()),
            _ if self.db.is_read_only() => Err(read_only_refusal()),
            Backing::Memory => self.reset_memory(),
            Backing::Opfs(vfs) => self.reset_opfs(vfs),
        }
    }
}

impl RelateDb {
    /// The fallible body of [`Self::execute`]: the three argument checks
    /// in sequence, then the engine call — the exported method maps the
    /// one refusal to an `error` envelope.
    fn execute_inner(
        &mut self,
        query: JsString,
        params_json: Option<JsString>,
        options: Option<JsValue>,
    ) -> Result<String, String> {
        let query = wire_string(&query, "query")?;
        let params_json = wire_optional_string(params_json.as_ref(), "paramsJson")?;
        let options_json = json_text_from_js(options, "execute options")?;
        Ok(execute_wire_with_options(
            &mut self.conn,
            &query,
            params_json.as_deref(),
            options_json.as_deref(),
        )
        .to_string())
    }

    /// The fallible body of [`Self::classify`].
    fn classify_inner(
        &mut self,
        query: JsString,
        params_json: Option<JsString>,
    ) -> Result<String, String> {
        let query = wire_string(&query, "query")?;
        let params_json = wire_optional_string(params_json.as_ref(), "paramsJson")?;
        Ok(classify_wire(&mut self.conn, &query, params_json.as_deref()).to_string())
    }

    /// The fallible body of [`Self::execute_script`].
    fn execute_script_inner(
        &mut self,
        script: JsString,
        params_json: Option<JsString>,
    ) -> Result<Vec<String>, String> {
        let script = wire_string(&script, "script")?;
        let params_json = wire_optional_string(params_json.as_ref(), "paramsJson")?;
        Ok(
            run_script_wire(&mut self.conn, &script, params_json.as_deref())
                .iter()
                .map(|envelope| envelope.to_string())
                .collect(),
        )
    }

    /// Swap fresh handles in, dropping the old connection before the old
    /// database — the struct's drop order, stated once for every swap.
    fn install_handles(&mut self, mut conn: Connection, db: Database) {
        // The per-connection statement policy rides the swap: the fresh
        // connection takes the statement budget (ADR-0815) and the host's
        // cancel flag (ADR-0870) from the one it replaces. A new per-
        // connection knob is carried here too.
        conn.set_statement_timeout(self.conn.statement_timeout());
        conn.set_cancel_signal(self.conn.cancel_signal().cloned());
        let old_conn = std::mem::replace(&mut self.conn, conn);
        let old_db = std::mem::replace(&mut self.db, db);
        drop(old_conn);
        drop(old_db);
    }

    /// The memory reset: the fresh writable store opens BEFORE the live
    /// handle drops, so a failed open leaves the handle as it was.
    fn reset_memory(&mut self) -> Result<(), JsError> {
        let (conn, db) = memory_db(self.options.clone())?;
        self.install_handles(conn, db);
        Ok(())
    }

    /// The OPFS reset: the wipe needs the old handle closed first, so the
    /// handle parks on a fresh READ-ONLY in-memory database, marked
    /// [`Backing::FailedReset`], before the wipe and reopen. If either
    /// fails it stays parked, where every later write fails closed —
    /// never silently landing in a memory store the caller cannot see.
    fn reset_opfs(&mut self, vfs: Arc<OpfsVfs>) -> Result<(), JsError> {
        // The park is a throwaway sink whose one relevant fact is its
        // read-only mode.
        let (conn, db) = memory_db(OpenOptions::with_mode(OpenMode::ReadOnly))?;
        self.install_handles(conn, db);
        self.backing = Backing::FailedReset;
        self.reopen_wiped(&vfs).map_err(to_js_err)?;
        self.backing = Backing::Opfs(vfs);
        Ok(())
    }

    /// Wipe the OPFS store behind `vfs` and reopen it with the handle's
    /// own open request, swapping the fresh handles in.
    fn reopen_wiped(&mut self, vfs: &Arc<OpfsVfs>) -> relate::Result<()> {
        vfs.wipe()?;
        let (conn, db) = opfs_db(vfs, self.options.clone())?;
        self.install_handles(conn, db);
        Ok(())
    }

    /// Assemble a `RelateDb` handle from an opened `(Connection, Database)` pair and emit all preview warnings.
    fn from_opened(
        (conn, db): (Connection, Database),
        backing: Backing,
        request: OpenRequest,
    ) -> RelateDb {
        emit_preview_warnings(&request.preview_warnings);
        emit_preview_warnings(db.preview_warnings());
        RelateDb {
            conn,
            db,
            backing,
            options: request.options,
        }
    }

    /// The clone's post-prepare tail (ADR-0836): bytes into the prepared
    /// pool, and the engine's returned pair — the store opened in the
    /// codec the clone published with its one connection, every failed
    /// exit's cleanup owned by the engine beside the publish's own.
    /// Plain Rust so the surface's own tests drive it on a fake-slot
    /// pool — the real `prepare` is wasm-JS those tests stub out.
    fn clone_into_prepared(
        bytes: &[u8],
        vfs: &Arc<OpfsVfs>,
        request: OpenRequest,
    ) -> Result<RelateDb, JsError> {
        let opened = Database::clone_from_bytes_into_vfs(
            bytes,
            Arc::clone(vfs) as Arc<dyn Vfs>,
            request.options.clone(),
            CloneOptions::default(),
        )
        .map_err(to_js_err)?;
        Ok(Self::from_opened(
            opened,
            Backing::Opfs(Arc::clone(vfs)),
            request,
        ))
    }
}

/// The one refusal a reset gives a read-only handle — opened read-only,
/// or parked by a failed reset.
fn read_only_refusal() -> JsError {
    JsError::new("database is read-only")
}

/// The `setCancelSignal` argument as the engine's flag (ADR-0870): refused
/// unless it is an `Int32Array` over a `SharedArrayBuffer`, which a page
/// that is not cross-origin isolated cannot construct.
fn cancel_signal(view: js_sys::Int32Array) -> Result<relate::CancelSignal, JsError> {
    relate::CancelSignal::new(view).ok_or_else(|| {
        JsError::new(
            "setCancelSignal: expected a non-empty Int32Array over a SharedArrayBuffer \
             (a cross-origin-isolated page, or Node, Deno or Bun, can construct one)",
        )
    })
}

/// The `setStatementTimeout` argument as a budget (ADR-0815): `None` clears
/// it; a negative, NaN or unrepresentable number of milliseconds is refused.
fn statement_timeout(ms: Option<f64>) -> Result<Option<std::time::Duration>, JsError> {
    let Some(ms) = ms else { return Ok(None) };
    let limit = std::time::Duration::try_from_secs_f64(ms / 1000.0).map_err(|_| {
        JsError::new(&format!(
            "setStatementTimeout: expected a finite, non-negative number of milliseconds, got {ms}"
        ))
    })?;
    // 0 is "no bound", the same answer the engine's own setter gives; a
    // positive value that rounds to zero is refused, never silently unbound.
    if ms > 0.0 && limit.is_zero() {
        return Err(JsError::new(&format!(
            "setStatementTimeout: {ms} ms is below the clock's resolution"
        )));
    }
    Ok((!limit.is_zero()).then_some(limit))
}

fn open_mode(read_only: bool) -> OpenMode {
    if read_only {
        OpenMode::ReadOnly
    } else {
        OpenMode::Writable
    }
}

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = console, js_name = warn)]
    fn console_warn(s: &str);
}

fn emit_preview_warnings(warnings: &[relate::PreviewWarning]) {
    for warning in warnings {
        console_warn(&warning.to_string());
    }
}

struct OpenRequest {
    options: OpenOptions,
    preview_warnings: Vec<relate::PreviewWarning>,
}

#[cfg(test)]
impl OpenRequest {
    fn from_options(options: OpenOptions) -> Self {
        Self {
            options,
            preview_warnings: Vec::new(),
        }
    }
}

fn open_options(
    read_only: Option<bool>,
    preview: Option<String>,
    knobs: Option<JsValue>,
) -> Result<OpenRequest, JsError> {
    let parsed_preview = PreviewFeatures::parse_optional("preview", preview.as_deref());
    let knobs = json_text_from_js(knobs, "RelateDb options").map_err(to_js_err)?;
    let options = JsOpenOptions::parse(knobs.as_deref())
        .map_err(to_js_err)?
        .into_options(
            open_mode(read_only.unwrap_or(false)),
            parsed_preview.features(),
        );
    Ok(OpenRequest {
        options,
        preview_warnings: parsed_preview.warnings().to_vec(),
    })
}

/// A statement string's text at the one seam the exported statement
/// verbs' arguments cross (REL8-3302): wasm-bindgen's glue encodes a
/// `&str`/`String` argument with `TextEncoder`, which silently replaces
/// a lone UTF-16 surrogate with U+FFFD before Rust runs, so `execute`,
/// `classify` and `executeScript` take `JsString` — which crosses as a
/// handle — and check the pair structure here, where the true code
/// units are still visible. A value that is not a string at all, or one
/// carrying an unpaired surrogate, is refused with a message naming the
/// argument; a well-formed string converts losslessly. `paramsJson`
/// from `JSON.stringify` never trips the surrogate rule — it escapes
/// lone surrogates, and the engine's own JSON decode rejects the escape.
/// The remaining exported strings (`uri`, `preview`) keep the glue's
/// encoding: their own validators (the name grammar, the known preview
/// names) refuse what a substitution mangles.
fn wire_string(value: &JsString, what: &str) -> Result<String, String> {
    let js = JsValue::as_ref(value);
    if !js.is_string() {
        // `js_typeof` answers a JS string for any value, so the lossless
        // conversion cannot miss — the one invariant `expect` here.
        let kind = js
            .js_typeof()
            .as_string()
            .expect("typeof always answers a string");
        return Err(format!("{what} must be a string, got '{kind}'"));
    }
    if !value.is_valid_utf16() {
        return Err(format!(
            "{what} must be well-formed UTF-16: it contains a lone surrogate, \
             which would be silently replaced with U+FFFD at the WebAssembly \
             boundary; nothing was run"
        ));
    }
    Ok(String::from(value))
}

/// The optional form of [`wire_string`]: an absent `null`/`undefined`
/// argument stays no argument.
fn wire_optional_string(value: Option<&JsString>, what: &str) -> Result<Option<String>, String> {
    value.map(|text| wire_string(text, what)).transpose()
}

/// A JS options object as JSON text, the one seam both option objects
/// cross: `undefined` and `null` mean none, decided here once; a value
/// `JSON.stringify` cannot carry is an `<what> must be JSON-serializable`
/// message (the rejection is a JS TypeError — the raw seam's helper
/// reads it).
fn json_text_from_js(value: Option<JsValue>, what: &str) -> Result<Option<String>, String> {
    match value.filter(|v| !v.is_undefined() && !v.is_null()) {
        None => Ok(None),
        Some(object) => js_sys::JSON::stringify(&object)
            .map(|text| Some(String::from(text)))
            .map_err(|e| format!("{what} must be JSON-serializable: {}", js_value_message(e))),
    }
}

/// Open a store and connect its one session — the pair every handle
/// holds, assembled in one place.
fn connected(db: relate::Result<Database>) -> relate::Result<(Connection, Database)> {
    let db = db?;
    let conn = db.connect()?;
    Ok((conn, db))
}

fn memory_db(options: OpenOptions) -> Result<(Connection, Database), JsError> {
    connected(Database::open_with(":memory:", options)).map_err(to_js_err)
}

fn bundle_db(bytes: &[u8], options: OpenOptions) -> Result<(Connection, Database), JsError> {
    connected(Database::open_bundle_bytes(bytes, options)).map_err(to_js_err)
}

fn opfs_db(vfs: &Arc<OpfsVfs>, options: OpenOptions) -> relate::Result<(Connection, Database)> {
    connected(Database::open_vfs(Arc::clone(vfs) as Arc<dyn Vfs>, options))
}

/// The prepare head every OPFS-opening verb shares: the page's request
/// resolved first (a bad option refuses before OPFS is touched, while an
/// unrecognized preview name warns via `console.warn` and is ignored),
/// the `opfs://name` URI validated, then the pool prepared.
async fn prepared_opfs(
    uri: &str,
    read_only: Option<bool>,
    preview: Option<String>,
    options: Option<JsValue>,
) -> Result<(OpenRequest, Arc<OpfsVfs>), JsError> {
    let request = open_options(read_only, preview, options)?;
    let name = opfs_name(uri)?;
    let vfs = OpfsVfs::prepare(&name).await.map_err(to_js_err)?;
    Ok((request, vfs))
}

fn opfs_name(uri: &str) -> Result<String, JsError> {
    let Some(name) = uri.strip_prefix("opfs://") else {
        return Err(JsError::new(
            "OPFS open requires an opfs://name URI; use new RelateDb() for :memory:",
        ));
    };
    if !(1..=64).contains(&name.len())
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(JsError::new(
            "OPFS name must be 1-64 characters from [A-Za-z0-9_-]",
        ));
    }
    Ok(name.to_string())
}

/// Render a script's envelopes (JSON strings, as `executeScript` returns
/// them) as a recording (ADR-0131, ADR-0132): JSON `{kind, text, table,
/// graph, stats}` from `relate_formatter::recording`. Throws on an envelope
/// that is not wire JSON.
#[wasm_bindgen(js_name = renderResult)]
pub fn render_result(envelopes: Vec<String>) -> Result<String, JsError> {
    let values = envelopes
        .iter()
        .map(|text| serde_json::from_str(text))
        .collect::<Result<Vec<serde_json::Value>, _>>()
        .map_err(to_js_err)?;
    recording::render(&values)
        .map(|r| r.to_json().to_string())
        .map_err(to_js_err)
}

fn to_js_err(err: impl std::fmt::Display) -> JsError {
    JsError::new(&err.to_string())
}

/// The one downcast-and-read at the raw seam: a `JsValue` its caller
/// knows by provenance to be a JS `Error` (a thrown error's carried
/// value, or `JSON::stringify`'s TypeError rejection) read as its
/// message text. The unchecked `js_sys::Error::from` crossing lives
/// here and nowhere else — callers holding the typed `JsError` go
/// through [`js_error_message`] instead.
fn js_value_message(value: JsValue) -> String {
    String::from(js_sys::Error::from(value).message())
}

/// The one extraction of a thrown JS error's message text: `JsError`
/// and `js_sys::Error` carry no `Display` on wasm32, so the text
/// crosses through the `JsValue` and back. `pub` for the smoke tests,
/// the policy's second consumer — a non-`#[wasm_bindgen]` item crosses
/// into no shipped npm artifact.
pub fn js_error_message(err: JsError) -> String {
    js_value_message(JsValue::from(err))
}

#[cfg(test)]
mod tests;
