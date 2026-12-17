//! The exported surface's own pins (Node runner), extracted from
//! `bindings.rs` so the export surface and its test suite grow in
//! separate files (the `opfs` module's own split is the precedent): the
//! failed-reset parking contract, the classify export's ADR-0773
//! invariants, the explicit-transaction methods' ADR-0775 invariants,
//! and the bundle-bytes grammars' ADR-0836 pins. REL8-3302's
//! boundary-rule pins live in the `surrogate` child module. The reset
//! handle is assembled on a fake-slot OPFS pool — the real JS prepare
//! is stubbed out of unit tests.

mod surrogate;

use std::sync::Arc;

use js_sys::JsString;
use relate::{Database, OpenOptions};
use relate_storage::Vfs;
use wasm_bindgen::JsError;
use wasm_bindgen_test::wasm_bindgen_test;

use super::{js_error_message, Backing, OpenRequest, RelateDb};
use crate::opfs::fake::Pool;
use crate::opfs::OpfsVfs;

/// The committed fixture bundle the doc example also opens
/// (`docs/api/wasm/examples/open_bundle.js`, staged beside it by
/// `surfaces/relate-wasm/tests/examples.mjs`): a JSON-codec `.rl`
/// carrying one `:Tracked` node — the wasm32 build decodes JSON, and
/// one fixture serves the example and these pins.
const FIXTURE: &[u8] = include_bytes!("../../../../testdata/bundles/tracked.rl");

/// The same fixture with one un-checkpointed commit in its WAL: the
/// bytes-open replay proof for commits made after the last checkpoint,
/// shared with the native parity pin in `bundle_bytes_open.rs`.
const FIXTURE_TAIL: &[u8] = include_bytes!("../../../../testdata/bundles/tracked-tail.rl");

/// A Parquet-codec bundle (the native default codec): the form a
/// wasm32 build refuses — ADR-0105 keeps the Parquet codec off the
/// target, so browser-bound bundles publish in the JSON format.
const FIXTURE_PARQUET: &[u8] = include_bytes!("../../../../testdata/bundles/tracked-parquet.rl");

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

/// The `error` text of an envelope a refusal produced — the one
/// extraction, shared by this module's error-echo pins and the
/// `surrogate` child's refusal pins.
fn envelope_error(envelope: &serde_json::Value) -> &str {
    envelope["error"]
        .as_str()
        .expect("the refusal is an error envelope")
}

/// One refusal pin, stated once for the transaction lifecycle's
/// authored refusals (ADR-0028 §2/§4/§5): the call refuses, crossing
/// as a thrown JS error whose message names the engine's text — the
/// `semantic error: …` rendering the page sees on `err.message`.
fn refusal_names<T>(result: Result<T, JsError>, needle: &str) {
    let refusal = result.err().expect("the refusal crosses as a thrown error");
    assert_names(&js_error_message(refusal), &[needle]);
}

/// The one needle loop every refusal pin shares, whichever channel the
/// text crossed on — a thrown JS error's message here, an envelope's
/// `error` in the `surrogate` child module's pins.
fn assert_names(text: &str, needles: &[&str]) {
    for needle in needles {
        assert!(text.contains(needle), "the refusal names {needle}: {text}");
    }
}

/// ADR-0836's ephemeral grammar on the wasm surface, the #1382 shape: the
/// fixture bundle's bytes open with no pool and no OPFS copy — the read
/// is in-memory, nothing is materialized — the handle serves the store
/// the bytes carry, every write — `reset` included — fails closed with
/// the read-only refusal, and empty bytes refuse with the bytes form's
/// own emptiness text.
#[wasm_bindgen_test]
fn an_open_bundle_handle_is_read_only_and_serves_the_bundle() {
    let mut handle = RelateDb::open_bundle(FIXTURE, None, None).expect("the fixture opens");
    let found = handle.execute(
        JsString::from("MATCH (n:Tracked) RETURN count(n) AS c"),
        None,
        None,
    );
    assert!(
        found.contains("\"c\":1"),
        "the bundle's node is served: {found}"
    );
    let write = handle.execute(JsString::from("CREATE (:Nope)"), None, None);
    assert!(
        write.contains("in read-only mode on this Neo4j instance"),
        "the write fails closed: {write}"
    );
    refusal_names(handle.reset(), "read-only");
    refusal_names(
        RelateDb::open_bundle(b"", None, None),
        "read-only open requires an existing database",
    );
}

/// The #1382 replay ask: commits made after the bundle's last
/// checkpoint — the WAL tail the bytes carry — replay on the
/// ephemeral open, so the page sees the store as of the bundle's
/// final commit, not its checkpoint. The same fixture bytes back the
/// native parity pin in `bundle_bytes.rs`.
#[wasm_bindgen_test]
fn an_open_bundle_handle_replays_commits_past_the_last_checkpoint() {
    let mut handle =
        RelateDb::open_bundle(FIXTURE_TAIL, None, None).expect("the tail fixture opens");
    let tracked = handle.execute(
        JsString::from("MATCH (n:Tracked) RETURN count(n) AS c"),
        None,
        None,
    );
    assert!(
        tracked.contains("\"c\":1"),
        "the checkpointed node loads: {tracked}"
    );
    let tail = handle.execute(
        JsString::from("MATCH (n:Tail) RETURN count(n) AS c"),
        None,
        None,
    );
    assert!(
        tail.contains("\"c\":1"),
        "the un-checkpointed commit replays: {tail}"
    );
}

/// The JSON-checkpoint constraint (ADR-0085, ADR-0105): a bundle whose
/// checkpoint is Parquet — the native default codec — refuses with the
/// typed codec-unavailable error, whose wasm32 hint names the fix a
/// page can act on (republish in JSON), pinned verbatim for both
/// grammars; browser-openable bundles carry a JSON checkpoint (or none
/// yet).
const PARQUET_REFUSAL: &str = "storage error: parquet snapshot codec is not compiled into this build (the browser (wasm32) build reads JSON or Markdown checkpoints only — republish the bundle with `relate clone --to-snapshot-format json SOURCE DEST.rl`)";

fn parquet_refusal_message(result: Result<RelateDb, JsError>) -> String {
    js_error_message(result.err().expect("the parquet checkpoint refuses"))
}

#[wasm_bindgen_test]
fn a_parquet_checkpoint_bundle_refuses_with_the_codec_error() {
    assert_eq!(
        parquet_refusal_message(RelateDb::open_bundle(FIXTURE_PARQUET, None, None)),
        PARQUET_REFUSAL,
    );
}

#[wasm_bindgen_test]
fn a_parquet_checkpoint_bundle_refuses_the_clone_with_the_codec_error() {
    let pool = Pool::new(8);
    let vfs = Arc::new(pool.open());
    assert_eq!(
        parquet_refusal_message(RelateDb::clone_into_prepared(
            FIXTURE_PARQUET,
            &vfs,
            OpenRequest::from_options(OpenOptions::default()),
        )),
        PARQUET_REFUSAL,
    );
    assert!(
        vfs.list_dir("").unwrap().is_empty(),
        "the refused source never fills the destination"
    );
}

/// ADR-0836's durable grammar on the wasm surface: the bytes clone
/// into a fresh pool, the returned handle is writable and serves the
/// bundle's store, and the exclusive-create contract refuses a pool
/// that already holds a store — untouched.
#[wasm_bindgen_test]
fn a_clone_bundle_materializes_a_writable_store_and_refuses_an_occupied_pool() {
    let pool = Pool::new(8);
    let vfs = Arc::new(pool.open());
    let mut handle = RelateDb::clone_into_prepared(
        FIXTURE,
        &vfs,
        OpenRequest::from_options(OpenOptions::default()),
    )
    .expect("the clone lands");
    let found = handle.execute(
        JsString::from("MATCH (n:Tracked) RETURN count(n) AS c"),
        None,
        None,
    );
    assert!(
        found.contains("\"c\":1"),
        "the clone serves the bundle: {found}"
    );
    handle.execute(JsString::from("CREATE (:Landed)"), None, None);
    let kept = handle.execute(
        JsString::from("MATCH (n:Landed) RETURN count(n) AS c"),
        None,
        None,
    );
    assert!(
        kept.contains("\"c\":1"),
        "the cloned store is writable: {kept}"
    );
    refusal_names(
        RelateDb::clone_into_prepared(
            FIXTURE,
            &vfs,
            OpenRequest::from_options(OpenOptions::default()),
        ),
        "clone destination already exists",
    );
}

/// The ADR-0161 analogue for a pool: a clone whose publish fails —
/// here at the first file the destination creates — empties the
/// pool back, so the same name is reusable: a fresh clone into the
/// healed pool succeeds. The mid-publish shape (entries already
/// landed) is the native pin in `bundle_bytes.rs`; this one proves
/// the surface's pool contract end to end.
#[wasm_bindgen_test]
fn a_failed_clone_empties_the_pool_it_was_creating() {
    let pool = Pool::new(8);
    let vfs = Arc::new(pool.open());
    pool.fail_all_flushes();
    refusal_names(
        RelateDb::clone_into_prepared(
            FIXTURE,
            &vfs,
            OpenRequest::from_options(OpenOptions::default()),
        ),
        "flush failed",
    );
    assert!(
        vfs.list_dir("").unwrap().is_empty(),
        "the failure emptied the pool"
    );
    pool.heal_all_flushes();
    RelateDb::clone_into_prepared(
        FIXTURE,
        &vfs,
        OpenRequest::from_options(OpenOptions::default()),
    )
    .expect("the emptied pool is reusable");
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
    let db = Database::open_vfs(Arc::clone(&vfs) as Arc<dyn Vfs>, OpenOptions::default()).unwrap();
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
    let envelope = handle.execute(JsString::from("CREATE (:NeverLanded)"), None, None);
    assert!(
        envelope.contains("in read-only mode on this Neo4j instance"),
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
    let envelope = handle.execute(JsString::from("CREATE (:Landed)"), None, None);
    assert!(
        !envelope.contains("in read-only mode on this Neo4j instance"),
        "the fresh memory database is writable, envelope: {envelope}"
    );
    let found = handle.execute(
        JsString::from("MATCH (n:Landed) RETURN count(n) AS c"),
        None,
        None,
    );
    assert!(found.contains("\"c\""), "the write landed: {found}");
}

/// ADR-0815: a bounded statement ends with the timeout error, the
/// handle keeps its data, and clearing the bound lets work finish.
#[wasm_bindgen_test]
fn a_statement_timeout_ends_the_statement_and_leaves_the_handle_usable() {
    let mut handle = memory_handle(OpenOptions::default());
    handle.execute(
        JsString::from("UNWIND range(1, 300) AS i CREATE (:N {i: i})"),
        None,
        None,
    );
    handle.set_statement_timeout(Some(50.0)).unwrap();
    let slow = handle.execute(
        JsString::from("MATCH (a:N), (b:N), (c:N), (d:N) RETURN count(*) AS n"),
        None,
        None,
    );
    assert!(slow.contains("timed out"), "bounded statement: {slow}");
    handle.set_statement_timeout(None).unwrap();
    let count = handle.execute(
        JsString::from("MATCH (n:N) RETURN count(n) AS c"),
        None,
        None,
    );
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
    handle.execute(
        JsString::from("UNWIND range(1, 300) AS i CREATE (:N {i: i})"),
        None,
        None,
    );
    let slow = handle.execute(
        JsString::from("MATCH (a:N), (b:N), (c:N), (d:N) RETURN count(*) AS n"),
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
    let envelope = envelope_of(&handle.classify(JsString::from("PROFILE CREATE (n:Person)"), None));
    assert_eq!(envelope["queryType"], "w");
    assert_eq!(envelope["writeRouted"], true);
    assert!(envelope["plan"].is_object(), "the plan rides: {envelope}");
    assert!(envelope["rows"]
        .as_array()
        .expect("rows is an array")
        .is_empty());
    let count = handle.execute(
        JsString::from("MATCH (n:Person) RETURN count(n) AS c"),
        None,
        None,
    );
    assert!(count.contains("\"c\":0"), "nothing executed: {count}");
    // ADR-0937: dead writes and read-only LOAD CSV report queryType "r" with
    // writeRouted true, while a pure read has writeRouted false.
    let dead =
        envelope_of(&handle.classify(JsString::from("MATCH (n) WHERE false CREATE (:Zed)"), None));
    assert_eq!(dead["queryType"], "r");
    assert_eq!(dead["writeRouted"], true);
    let load_csv = envelope_of(&handle.classify(
        JsString::from("LOAD CSV FROM 'file:///x.csv' AS r RETURN r"),
        None,
    ));
    assert_eq!(load_csv["queryType"], "r");
    assert_eq!(load_csv["writeRouted"], true);
    let read = envelope_of(&handle.classify(JsString::from("MATCH (n) RETURN n"), None));
    assert_eq!(read["queryType"], "r");
    assert_eq!(read["writeRouted"], false);
}

#[wasm_bindgen_test]
fn classify_echoes_a_syntax_error_as_sent_and_binds_parameters() {
    // ADR-0773's second and third invariants: the caller's own echo
    // (no injected EXPLAIN prefix, byte-identical to the run's
    // report), and parameters bound so the plan is the run's.
    let mut handle = memory_handle(OpenOptions::default());
    let classified = envelope_of(&handle.classify(JsString::from("MATCH (n RETURN n"), None));
    let ran = envelope_of(&handle.execute(JsString::from("MATCH (n RETURN n"), None, None));
    let classified = envelope_error(&classified);
    let ran = envelope_error(&ran);
    assert_eq!(classified, ran, "the caller's own echo");
    assert!(!classified.contains("EXPLAIN"), "no injected prefix");

    let envelope = envelope_of(&handle.classify(
        JsString::from("MATCH (n:Person {name: $name}) RETURN n"),
        Some(JsString::from(r#"{"name": "Ada"}"#)),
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
    handle.execute(
        JsString::from("CREATE (:I {id: 1, closed: false})"),
        None,
        None,
    );
    handle.begin().unwrap();
    handle.execute(
        JsString::from("MATCH (i:I) SET i.closed = true"),
        None,
        None,
    );
    let seen = envelope_of(&handle.execute(
        JsString::from("MATCH (i:I) RETURN i.closed AS closed"),
        None,
        None,
    ));
    assert_eq!(
        seen["rows"][0]["closed"], true,
        "the set is visible inside the transaction"
    );
    handle.rollback().unwrap();
    let after = envelope_of(&handle.execute(
        JsString::from("MATCH (i:I) RETURN i.closed AS closed"),
        None,
        None,
    ));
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
    handle.execute(JsString::from("CREATE (:Kept)"), None, None);
    let bookmark = handle.commit().unwrap().expect("the transaction wrote");
    assert!(
        bookmark.starts_with("relate:"),
        "the bookmark is the commit sequence: {bookmark}"
    );
    let kept = envelope_of(&handle.execute(
        JsString::from("MATCH (n:Kept) RETURN count(n) AS c"),
        None,
        None,
    ));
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
    handle.execute(JsString::from("CREATE (:Gone)"), None, None);
    handle.reset().unwrap();
    let count = envelope_of(&handle.execute(
        JsString::from("MATCH (n:Gone) RETURN count(n) AS c"),
        None,
        None,
    ));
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
    let envelopes = handle.execute_script(JsString::from("CREATE (:A); CREATE (:B)"), None);
    assert_eq!(envelopes.len(), 2, "both statements ran");
    for (n, envelope) in envelopes.iter().enumerate() {
        let envelope = envelope_of(envelope);
        assert!(
            envelope["error"].is_null(),
            "statement {n} ran clean: {envelope}"
        );
    }
    handle.rollback().unwrap();
    let count =
        envelope_of(&handle.execute(JsString::from("MATCH (n) RETURN count(n) AS c"), None, None));
    assert_eq!(
        count["rows"][0]["c"], 0,
        "the script's statements joined the transaction"
    );
}
