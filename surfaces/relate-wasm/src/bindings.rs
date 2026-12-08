//! The exported JavaScript surface: `wasm-bindgen` wrappers around
//! `relate::Database` — compiled for wasm32 only, re-exported from the
//! crate root. The OPFS core it opens through lives in `super::opfs`,
//! which compiles on every target for its native unit tests.

use std::sync::Arc;

use relate::{
    classify_wire, error_envelope, execute_wire_with_options, run_script_wire, Connection,
    Database, OpenMode, OpenOptions, PreviewFeatures,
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
    /// `new`: the handle was built in-memory.
    Memory,
    /// `open`: the handle serves an OPFS store through this VFS.
    Opfs(Arc<OpfsVfs>),
    /// An OPFS reset failed: the handle is parked on a read-only memory
    /// database, and the failure was reported.
    FailedReset,
}

#[wasm_bindgen]
impl RelateDb {
    /// `readOnly` loads once and refuses writes (ADR-0136). Omit it, or pass
    /// false, to keep the writable open. `new RelateDb()` stays writable.
    /// `preview` is the typed preview opt-in (ADR-0719) — a comma-separated
    /// feature-name list, the same grammar as the CLI's `--preview`; the
    /// only opt-in source a wasm host has, unioned at the open with the
    /// store's own `relate.yaml`. A bad name fails the construction.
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
        let options = open_options(read_only, preview, options)?;
        let (conn, db) = memory_db(options.clone())?;
        Ok(RelateDb {
            conn,
            db,
            backing: Backing::Memory,
            options,
        })
    }

    /// Open `opfs://<name>` in a dedicated worker (ADR-0145).
    ///
    /// `<name>` is one segment of 1–64 characters from `[A-Za-z0-9_-]`.
    /// On the page thread this rejects before touching OPFS. `readOnly`
    /// loads once and refuses writes (ADR-0136); omit it to stay writable.
    /// `preview` is the typed preview opt-in (ADR-0719) — the same grammar
    /// as the constructor's, the only opt-in source a wasm host has,
    /// unioned at the open with the store's own `relate.yaml`. `options` is
    /// the constructor's engine-knob object.
    pub async fn open(
        uri: &str,
        read_only: Option<bool>,
        preview: Option<String>,
        options: Option<JsValue>,
    ) -> Result<RelateDb, JsError> {
        let options = open_options(read_only, preview, options)?;
        let name = opfs_name(uri)?;
        let vfs = OpfsVfs::prepare(&name).await.map_err(to_js_err)?;
        let (conn, db) = opfs_db(&vfs, options.clone()).map_err(to_js_err)?;
        Ok(RelateDb {
            conn,
            db,
            backing: Backing::Opfs(vfs),
            options,
        })
    }

    /// Run one statement (`relate::execute_wire_with_options`, ADR-0816):
    /// its wire envelope. `options` is an optional object; `{ readOnly:
    /// true }` runs this statement under the read access mode on a
    /// writable handle — a statement that would write is refused as an
    /// `error` in the envelope with no stats, and the handle's mode is
    /// unchanged afterwards. An unknown key or wrong type is an `error`
    /// envelope too, and the statement does not run.
    pub fn execute(
        &mut self,
        query: &str,
        params_json: Option<String>,
        options: Option<JsValue>,
    ) -> String {
        let options_json = match json_text_from_js(options, "execute options") {
            Ok(text) => text,
            Err(message) => return error_envelope(&message).to_string(),
        };
        execute_wire_with_options(
            &mut self.conn,
            query,
            params_json.as_deref(),
            options_json.as_deref(),
        )
        .to_string()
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

    /// Classify one statement without executing it (`relate::classify_wire`,
    /// ADR-0773): the wire envelope of the statement **as sent** — no
    /// columns or rows, the structured plan and the plan-time
    /// notifications, plus `queryType`, the plan-derived classification
    /// the envelope carries only here. A caller-typed `PROFILE`
    /// classifies as the statement it wraps and never runs; a syntax
    /// error echoes the caller's own statement, caret included, exactly
    /// as `execute` reports it.
    pub fn classify(&mut self, query: &str, params_json: Option<String>) -> String {
        classify_wire(&mut self.conn, query, params_json.as_deref()).to_string()
    }

    /// Run a script of one or more statements (`relate::run_script_wire`,
    /// ADR-0131): one envelope per statement run, stopping after the first
    /// error; none for a blank or comment-only script.
    #[wasm_bindgen(js_name = executeScript)]
    pub fn execute_script(&mut self, script: &str, params_json: Option<String>) -> Vec<String> {
        run_script_wire(&mut self.conn, script, params_json.as_deref())
            .iter()
            .map(|envelope| envelope.to_string())
            .collect()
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
    /// Swap fresh handles in, dropping the old connection before the old
    /// database — the struct's drop order, stated once for every swap.
    fn install_handles(&mut self, mut conn: Connection, db: Database) {
        // The page's statement budget (ADR-0815) rides the swap: the fresh
        // connection takes it from the one it replaces.
        conn.set_statement_timeout(self.conn.statement_timeout());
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
}

/// The one refusal a reset gives a read-only handle — opened read-only,
/// or parked by a failed reset.
fn read_only_refusal() -> JsError {
    JsError::new("database is read-only")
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

/// The page's open request, built once at the JS boundary: `readOnly`
/// absent or false stays writable, and the preview parameter resolves
/// with the one grammar (ADR-0719) — a bad name throws here, naming the
/// known features; absent opts into nothing.
fn open_options(
    read_only: Option<bool>,
    preview: Option<String>,
    knobs: Option<JsValue>,
) -> Result<OpenOptions, JsError> {
    let preview =
        PreviewFeatures::parse_optional("preview", preview.as_deref()).map_err(to_js_err)?;
    let knobs = json_text_from_js(knobs, "RelateDb options").map_err(to_js_err)?;
    Ok(JsOpenOptions::parse(knobs.as_deref())
        .map_err(to_js_err)?
        .into_options(open_mode(read_only.unwrap_or(false)), preview))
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

fn opfs_db(vfs: &Arc<OpfsVfs>, options: OpenOptions) -> relate::Result<(Connection, Database)> {
    connected(Database::open_vfs(Arc::clone(vfs) as Arc<dyn Vfs>, options))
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
mod tests {
    //! The exported surface's own pins (Node runner): the failed-reset
    //! parking contract, the classify export's ADR-0773 invariants, and
    //! the explicit-transaction methods' ADR-0775 invariants. The reset
    //! handle is assembled on a fake-slot OPFS pool — the real JS prepare
    //! is stubbed out of unit tests.

    use std::sync::Arc;

    use relate::{Database, OpenOptions};
    use relate_storage::Vfs;
    use wasm_bindgen::JsError;
    use wasm_bindgen_test::wasm_bindgen_test;

    use super::{js_error_message, Backing, RelateDb};
    use crate::opfs::tests::Pool;
    use crate::opfs::OpfsVfs;

    /// An in-memory handle with `options` — the one assembly every
    /// memory-backed test shares, so the handle's `options` field is the
    /// open's own value, spelled once.
    fn memory_handle(options: OpenOptions) -> RelateDb {
        let (conn, db) = super::memory_db(options.clone()).unwrap();
        RelateDb {
            conn,
            db,
            backing: Backing::Memory,
            options,
        }
    }

    /// Parse an envelope the surface returned — the FFI classify test's
    /// shape-naming convention, so a regression reports the shape failure,
    /// not serde's generic one.
    fn envelope_of(text: &str) -> serde_json::Value {
        serde_json::from_str(text).expect("the surface's envelope is JSON")
    }

    /// One refusal pin, stated once for the transaction lifecycle's
    /// authored refusals (ADR-0028 §2/§4/§5): the call refuses, crossing
    /// as a thrown JS error whose message names the engine's text — the
    /// `semantic error: …` rendering the page sees on `err.message`.
    fn refusal_names<T>(result: Result<T, JsError>, needle: &str) {
        let refusal = result.err().expect("the refusal crosses as a thrown error");
        assert!(
            js_error_message(refusal).contains(needle),
            "the refusal names the authored text"
        );
    }

    #[wasm_bindgen_test]
    fn a_failed_reset_parks_the_handle_where_writes_fail_closed() {
        // A failed OPFS reset must not leave the handle on a writable
        // memory database: every later write would land in a store the
        // caller cannot see. The handle parks READ-ONLY instead, so the
        // write fails closed with the engine's authored read-only
        // refusal, and the backing state names what happened.
        let pool = Pool::new(8);
        let vfs: Arc<OpfsVfs> = Arc::new(pool.open());
        let db =
            Database::open_vfs(Arc::clone(&vfs) as Arc<dyn Vfs>, OpenOptions::default()).unwrap();
        let conn = db.connect().unwrap();
        let mut handle = RelateDb {
            conn,
            db,
            backing: Backing::Opfs(Arc::clone(&vfs)),
            options: OpenOptions::default(),
        };
        // The wipe fails: an untouched slot's flush refuses.
        pool.fail_wipe();
        assert!(handle.reset().is_err(), "the refused flush fails the reset");

        // A subsequent write fails closed with the typed refusal — it
        // never silently lands in the invisible parked memory store.
        let envelope = handle.execute("CREATE (:NeverLanded)", None, None);
        assert!(
            envelope.contains("database is read-only"),
            "the write fails closed, envelope: {envelope}"
        );
    }

    #[wasm_bindgen_test]
    fn a_memory_database_reset_returns_a_fresh_writable_memory_database() {
        // The Memory arm of the same branch: a reset on an in-memory
        // handle replaces it with a fresh writable one, opened before
        // the old one drops.
        let mut handle = memory_handle(OpenOptions::default());
        handle.reset().unwrap();
        let envelope = handle.execute("CREATE (:Landed)", None, None);
        assert!(
            !envelope.contains("database is read-only"),
            "the fresh memory database is writable, envelope: {envelope}"
        );
        let found = handle.execute("MATCH (n:Landed) RETURN count(n) AS c", None, None);
        assert!(found.contains("\"c\""), "the write landed: {found}");
    }

    /// ADR-0815: a bounded statement ends with the timeout error, the
    /// handle keeps its data, and clearing the bound lets work finish.
    #[wasm_bindgen_test]
    fn a_statement_timeout_ends_the_statement_and_leaves_the_handle_usable() {
        let mut handle = memory_handle(OpenOptions::default());
        handle.execute("UNWIND range(1, 300) AS i CREATE (:N {i: i})", None, None);
        handle.set_statement_timeout(Some(50.0)).unwrap();
        let slow = handle.execute(
            "MATCH (a:N), (b:N), (c:N), (d:N) RETURN count(*) AS n",
            None,
            None,
        );
        assert!(slow.contains("timed out"), "bounded statement: {slow}");
        handle.set_statement_timeout(None).unwrap();
        let count = handle.execute("MATCH (n:N) RETURN count(n) AS c", None, None);
        assert!(count.contains("\"c\":300"), "data intact: {count}");
        refusal_names(handle.set_statement_timeout(Some(-1.0)), "non-negative");
        refusal_names(handle.set_statement_timeout(Some(f64::NAN)), "non-negative");
        refusal_names(handle.set_statement_timeout(Some(1e300)), "non-negative");
    }

    /// A reset's fresh connection keeps the bound the page set.
    #[wasm_bindgen_test]
    fn a_reset_keeps_the_statement_timeout() {
        let mut handle = memory_handle(OpenOptions::default());
        handle.set_statement_timeout(Some(50.0)).unwrap();
        handle.reset().unwrap();
        handle.execute("UNWIND range(1, 300) AS i CREATE (:N {i: i})", None, None);
        let slow = handle.execute(
            "MATCH (a:N), (b:N), (c:N), (d:N) RETURN count(*) AS n",
            None,
            None,
        );
        assert!(slow.contains("timed out"), "still bounded: {slow}");
    }

    #[wasm_bindgen_test]
    fn classify_answers_the_type_as_sent_and_executes_nothing() {
        // ADR-0773's first invariant on the wasm surface: a PROFILE-wrapped
        // write classifies `w` and leaves the graph untouched.
        let mut handle = memory_handle(OpenOptions::default());
        let envelope = envelope_of(&handle.classify("PROFILE CREATE (n:Person)", None));
        assert_eq!(envelope["queryType"], "w");
        assert!(envelope["plan"].is_object(), "the plan rides: {envelope}");
        assert!(envelope["rows"]
            .as_array()
            .expect("rows is an array")
            .is_empty());
        let count = handle.execute("MATCH (n:Person) RETURN count(n) AS c", None, None);
        assert!(count.contains("\"c\":0"), "nothing executed: {count}");
    }

    #[wasm_bindgen_test]
    fn classify_echoes_a_syntax_error_as_sent_and_binds_parameters() {
        // ADR-0773's second and third invariants: the caller's own echo
        // (no injected EXPLAIN prefix, byte-identical to the run's
        // report), and parameters bound so the plan is the run's.
        let mut handle = memory_handle(OpenOptions::default());
        let classified = envelope_of(&handle.classify("MATCH (n RETURN n", None));
        let ran = envelope_of(&handle.execute("MATCH (n RETURN n", None, None));
        let classified = classified["error"]
            .as_str()
            .expect("the error envelope carries a message");
        let ran = ran["error"]
            .as_str()
            .expect("the error envelope carries a message");
        assert_eq!(classified, ran, "the caller's own echo");
        assert!(!classified.contains("EXPLAIN"), "no injected prefix");

        let envelope = envelope_of(&handle.classify(
            "MATCH (n:Person {name: $name}) RETURN n",
            Some(r#"{"name": "Ada"}"#.to_string()),
        ));
        assert_eq!(envelope["queryType"], "r");
        assert!(envelope["error"].is_null(), "parameters bound: {envelope}");
    }

    #[wasm_bindgen_test]
    fn a_rollback_discards_the_writes_the_page_read_in_between() {
        // The what-if ADR-0775 exists for: set a value, read it back,
        // put it back — one transaction, no compensating write
        // (ADR-0028 §3: the connection sees its own uncommitted writes).
        let mut handle = memory_handle(OpenOptions::default());
        handle.execute("CREATE (:I {id: 1, closed: false})", None, None);
        handle.begin().unwrap();
        handle.execute("MATCH (i:I) SET i.closed = true", None, None);
        let seen =
            envelope_of(&handle.execute("MATCH (i:I) RETURN i.closed AS closed", None, None));
        assert_eq!(
            seen["rows"][0]["closed"], true,
            "the set is visible inside the transaction"
        );
        handle.rollback().unwrap();
        let after =
            envelope_of(&handle.execute("MATCH (i:I) RETURN i.closed AS closed", None, None));
        assert_eq!(
            after["rows"][0]["closed"], false,
            "the rollback discarded the write"
        );
    }

    #[wasm_bindgen_test]
    fn a_commit_returns_the_bookmark_and_keeps_the_writes() {
        // ADR-0502 §7: the committed transaction's bookmark is the
        // `relate:<n>` commit sequence, and an empty transaction
        // fabricates none.
        let mut handle = memory_handle(OpenOptions::default());
        handle.begin().unwrap();
        handle.execute("CREATE (:Kept)", None, None);
        let bookmark = handle.commit().unwrap().expect("the transaction wrote");
        assert!(
            bookmark.starts_with("relate:"),
            "the bookmark is the commit sequence: {bookmark}"
        );
        let kept = envelope_of(&handle.execute("MATCH (n:Kept) RETURN count(n) AS c", None, None));
        assert_eq!(kept["rows"][0]["c"], 1, "the commit kept the write");

        handle.begin().unwrap();
        assert!(
            handle.commit().unwrap().is_none(),
            "an empty transaction commits nothing: no bookmark"
        );
    }

    #[wasm_bindgen_test]
    fn the_transaction_refusals_cross_as_thrown_errors() {
        // ADR-0028 §2/§4/§5: nested begin, and commit/rollback without a
        // transaction, refuse with the engine's authored text. The
        // surface's non-envelope failure channel is the thrown JS
        // error, so each pin reads the message the page would see on
        // `err.message` — the engine's `semantic error: …` rendering.
        let mut handle = memory_handle(OpenOptions::default());
        refusal_names(handle.commit(), "no transaction");
        refusal_names(handle.rollback(), "no transaction");
        handle.begin().unwrap();
        refusal_names(handle.begin(), "already in a transaction");
    }

    #[wasm_bindgen_test]
    fn a_reset_discards_an_open_transaction() {
        // Connection drop is the implicit rollback (ADR-0028 §5), and
        // reset() drops the connection: the open transaction's writes
        // never reach the fresh store.
        let mut handle = memory_handle(OpenOptions::default());
        handle.begin().unwrap();
        handle.execute("CREATE (:Gone)", None, None);
        handle.reset().unwrap();
        let count = envelope_of(&handle.execute("MATCH (n:Gone) RETURN count(n) AS c", None, None));
        assert_eq!(
            count["rows"][0]["c"], 0,
            "the transaction died with the connection"
        );
    }

    #[wasm_bindgen_test]
    fn an_execute_script_runs_inside_the_open_transaction() {
        // A script between begin and the end is that transaction's
        // statements (ADR-0775) — its per-statement auto-commit is the
        // no-transaction path, not a second commit channel. The
        // envelopes are asserted first, so the pin cannot pass by the
        // script never having run.
        let mut handle = memory_handle(OpenOptions::default());
        handle.begin().unwrap();
        let envelopes = handle.execute_script("CREATE (:A); CREATE (:B)", None);
        assert_eq!(envelopes.len(), 2, "both statements ran");
        for (n, envelope) in envelopes.iter().enumerate() {
            let envelope = envelope_of(envelope);
            assert!(
                envelope["error"].is_null(),
                "statement {n} ran clean: {envelope}"
            );
        }
        handle.rollback().unwrap();
        let count = envelope_of(&handle.execute("MATCH (n) RETURN count(n) AS c", None, None));
        assert_eq!(
            count["rows"][0]["c"], 0,
            "the script's statements joined the transaction"
        );
    }
}
