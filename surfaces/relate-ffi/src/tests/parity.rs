//! The C ABI runner of the cross-surface parity gate (ADR-1054): every
//! scenario of the shared set goes through `relate_query_params` and is
//! walked with the value accessors, then compared with the committed
//! reference.
//!
//! The normalizer applies only what `docs/api/c/spec.md` documents under
//! "Result shape and metadata" and "The value walker": the column names,
//! the cells by `relate_value_kind` and its in-kind accessors (a map's
//! entries in the engine's order, normalized into a keyed map), the query
//! type and resolved namespace accessors, and on a statement failure the
//! error shape's `gql_status` and `code`.

use std::ffi::CString;
use std::ptr;

use relate_test_support::parity::{
    compare, counters_from_wire, judge, load_reference, load_scenarios, notification_codes,
    reference_for, Failure, Outcome, Rows, Scenario, Surface, Val,
};
use serde_json::Value as Json;

use crate::params::*;
use crate::result::*;
use crate::support::{call_statement, result_error_shape, text, Session};
use crate::tabular::{relate_connection, relate_query_params};
use crate::value::*;

const SURFACE: Surface = Surface::CAbi;

fn c(s: &str) -> CString {
    CString::new(s).unwrap()
}

/// A value handle of a result that outlives every use of it (`run` destroys
/// the result only after the walk). Each method is one FFI call, so each
/// `unsafe` block carries one operation and one justification.
#[derive(Clone, Copy)]
struct Handle(*const relate_value);

impl Handle {
    fn kind(self) -> i32 {
        // SAFETY: the handle is live or NULL (see the type) and the call has no out-param.
        let kind = unsafe { relate_value_kind(self.0) };
        // A NULL handle means "no such value" (spec: The value walker), never a Cypher null.
        assert!(kind >= 0, "no such value: the ABI returned a NULL handle");
        kind
    }

    fn bool(self) -> bool {
        let mut b = 0u8;
        // SAFETY: live handle, `b` is an owned out-param.
        let status = unsafe { relate_value_bool(self.0, &mut b) };
        ok(status);
        b != 0
    }

    fn int(self) -> i64 {
        let mut i = 0i64;
        // SAFETY: live handle, `i` is an owned out-param.
        let status = unsafe { relate_value_int(self.0, &mut i) };
        ok(status);
        i
    }

    fn float(self) -> f64 {
        let mut f = 0f64;
        // SAFETY: live handle, `f` is an owned out-param.
        let status = unsafe { relate_value_float(self.0, &mut f) };
        ok(status);
        f
    }

    fn string(self) -> String {
        let mut len = 0usize;
        // SAFETY: live handle, `len` is an owned out-param.
        let p = unsafe { relate_value_string(self.0, &mut len) };
        bytes_to_string(p, len)
    }

    fn list_len(self) -> i64 {
        // SAFETY: live handle, no out-param.
        unsafe { relate_value_list_len(self.0) }
    }

    fn list_get(self, i: i64) -> Handle {
        // SAFETY: live handle; the child is owned by the same result.
        Handle(unsafe { relate_value_list_get(self.0, i) })
    }

    fn map_len(self) -> i64 {
        // SAFETY: live handle, no out-param.
        unsafe { relate_value_map_len(self.0) }
    }

    fn map_key(self, i: i64) -> String {
        let mut len = 0usize;
        // SAFETY: live handle, `len` is an owned out-param.
        let p = unsafe { relate_value_map_key(self.0, i, &mut len) };
        bytes_to_string(p, len)
    }

    fn map_get_raw(self, key: &str) -> *const relate_value {
        let key = c(key);
        // SAFETY: live handle, `key` is a NUL-terminated buffer owned for the call.
        unsafe { relate_value_map_get(self.0, key.as_ptr()) }
    }

    fn map_get(self, key: &str) -> Handle {
        let key = c(key);
        // SAFETY: live handle, `key` is a NUL-terminated buffer owned for the call.
        Handle(unsafe { relate_value_map_get(self.0, key.as_ptr()) })
    }
}

/// A result-owned NUL-terminated string as a Rust string (the support
/// hub's one reader).
fn owned(p: *const std::os::raw::c_char) -> String {
    // SAFETY: `p` is a live result-owned NUL-terminated string (NULL panics).
    unsafe { text(p) }
}

fn bytes_to_string(p: *const std::os::raw::c_char, len: usize) -> String {
    assert!(!p.is_null(), "an in-kind string accessor");
    // SAFETY: `p` is a result-owned buffer of `len` bytes, valid for this read.
    let bytes = unsafe { std::slice::from_raw_parts(p.cast::<u8>(), len) };
    String::from_utf8(bytes.to_vec()).expect("UTF-8")
}

type Status = crate::abi::relate_status;

fn ok(status: Status) {
    assert!(matches!(status, Status::RELATE_OK));
}

// Each putter below is one FFI call on a live builder owned by `run`, with
// NUL-terminated or length-bounded buffers owned for the call.

fn put_null(p: *mut relate_params, name: *const std::os::raw::c_char) -> Status {
    // SAFETY: live builder, `name` NULL or NUL-terminated.
    unsafe { relate_params_put_null(p, name, ptr::null_mut()) }
}

fn put_bool(p: *mut relate_params, name: *const std::os::raw::c_char, b: bool) -> Status {
    // SAFETY: live builder, `name` NULL or NUL-terminated.
    unsafe { relate_params_put_bool(p, name, u8::from(b), ptr::null_mut()) }
}

fn put_int(p: *mut relate_params, name: *const std::os::raw::c_char, i: i64) -> Status {
    // SAFETY: live builder, `name` NULL or NUL-terminated.
    unsafe { relate_params_put_int(p, name, i, ptr::null_mut()) }
}

fn put_string(p: *mut relate_params, name: *const std::os::raw::c_char, s: &str) -> Status {
    // SAFETY: live builder, `name` NULL or NUL-terminated, `s` is `len` bytes.
    unsafe { relate_params_put_string(p, name, s.as_ptr().cast(), s.len(), ptr::null_mut()) }
}

fn put_list(
    p: *mut relate_params,
    name: *const std::os::raw::c_char,
    child: &mut *mut relate_params,
) -> Status {
    // SAFETY: live builder, `name` NULL or NUL-terminated, `child` an owned out-param.
    unsafe { relate_params_put_list(p, name, child, ptr::null_mut()) }
}

/// Bind one plain-JSON parameter into `params` under `name` (a NULL name
/// appends inside a list builder).
fn put(params: *mut relate_params, name: Option<&str>, value: &Json) {
    let name = name.map(c);
    let np = name.as_ref().map_or(ptr::null(), |n| n.as_ptr());
    match value {
        Json::Null => ok(put_null(params, np)),
        Json::Bool(b) => ok(put_bool(params, np, *b)),
        Json::Number(n) => ok(put_int(params, np, n.as_i64().expect("integer parameters"))),
        Json::String(s) => ok(put_string(params, np, s)),
        Json::Array(items) => {
            let mut child: *mut relate_params = ptr::null_mut();
            ok(put_list(params, np, &mut child));
            for item in items {
                put(child, None, item);
            }
        }
        Json::Object(_) => panic!("scenario parameters have no map form"),
    }
}

/// One cell in the normalized form, by the documented kind enumerator.
fn normalize(v: Handle) -> Val {
    const NULL: i32 = relate_value_kind::RELATE_V_NULL as i32;
    const BOOL: i32 = relate_value_kind::RELATE_V_BOOL as i32;
    const INT: i32 = relate_value_kind::RELATE_V_INT as i32;
    const FLOAT: i32 = relate_value_kind::RELATE_V_FLOAT as i32;
    const STRING: i32 = relate_value_kind::RELATE_V_STRING as i32;
    const LIST: i32 = relate_value_kind::RELATE_V_LIST as i32;
    const MAP: i32 = relate_value_kind::RELATE_V_MAP as i32;
    match v.kind() {
        NULL => Val::Null,
        BOOL => Val::Bool(v.bool()),
        INT => Val::Int(v.int()),
        FLOAT => Val::float(v.float()),
        STRING => Val::Str(v.string()),
        LIST => Val::List(
            (0..v.list_len())
                .map(|i| normalize(v.list_get(i)))
                .collect(),
        ),
        MAP => Val::Map(
            (0..v.map_len())
                .map(|i| {
                    let key = v.map_key(i);
                    let value = normalize(v.map_get(&key));
                    (key, value)
                })
                .collect(),
        ),
        other => panic!("value kind {other} is not normalized in this slice"),
    }
}

/// One statement's result, destroyed exactly once on drop. Every read is
/// one FFI call on the live result.
struct Res(*mut relate_query_result);

impl Res {
    fn run(conn: *mut relate_connection, statement: &str, params: *const relate_params) -> Self {
        // SAFETY: `conn` is the live session's connection; `params` is NULL or a live builder.
        Res(unsafe { call_statement(relate_query_params, conn, statement, params, "query") })
    }

    fn is_error(&self) -> bool {
        // SAFETY: live result.
        unsafe { relate_result_is_error(self.0) == 1 }
    }

    fn error_shape(&self) -> Json {
        // SAFETY: live error result.
        unsafe { result_error_shape(self.0) }
    }

    fn column_count(&self) -> i64 {
        // SAFETY: live result.
        unsafe { relate_column_count(self.0) }
    }

    fn column_name(&self, i: i64) -> String {
        // SAFETY: live result; the name is result-owned.
        let p = unsafe { relate_column_name(self.0, i) };
        owned(p)
    }

    fn row_count(&self) -> i64 {
        // SAFETY: live result.
        unsafe { relate_row_count(self.0) }
    }

    fn cell(&self, row: i64, col: i64) -> Handle {
        // SAFETY: live good result; the handle lives until the result drops.
        Handle(unsafe { relate_value_at(self.0, row, col) })
    }

    fn query_type(&self) -> String {
        // SAFETY: live good result; the string is result-owned.
        let p = unsafe { relate_result_query_type(self.0) };
        owned(p)
    }

    fn namespace(&self) -> String {
        // SAFETY: live good result; the string is result-owned.
        let p = unsafe { relate_result_namespace(self.0) };
        owned(p)
    }

    /// `relate_result_stats`: the 11 counters as a JSON object (NULL on an
    /// error result, which `owned` refuses).
    fn stats_json(&self) -> Json {
        // SAFETY: live good result; the string is result-owned.
        let p = unsafe { relate_result_stats(self.0) };
        serde_json::from_str(&owned(p)).expect("stats JSON")
    }

    /// `relate_result_notifications`: the notification array, always present
    /// on a good result (NULL on an error result, which `owned` refuses).
    fn notifications_json(&self) -> Json {
        // SAFETY: live good result; the string is result-owned.
        let p = unsafe { relate_result_notifications(self.0) };
        serde_json::from_str(&owned(p)).expect("notifications JSON")
    }
}

impl Drop for Res {
    fn drop(&mut self) {
        // SAFETY: the result is destroyed here exactly once.
        unsafe { relate_destroy_result(self.0) }
    }
}

/// A params builder, freed on drop.
struct Params(*mut relate_params);

impl Params {
    fn new() -> Self {
        Params(relate_params_new())
    }
}

impl Drop for Params {
    fn drop(&mut self) {
        // SAFETY: the builder is freed here exactly once.
        unsafe { relate_params_free(self.0) }
    }
}

fn run(scenario: &Scenario) -> Outcome {
    let session = Session::open();
    let (_, conn) = session.handles();
    for statement in &scenario.setup {
        let result = Res::run(conn, statement, ptr::null());
        assert!(!result.is_error(), "{}: setup `{statement}`", scenario.id);
    }
    let params = Params::new();
    for (name, value) in &scenario.parameters {
        put(params.0, Some(name), value);
    }
    let result = Res::run(conn, &scenario.statement, params.0);
    if result.is_error() {
        let shape = result.error_shape();
        return Outcome::Failed(Failure {
            gql_status: shape["gql_status"].as_str().map(str::to_string),
            neo4j_code: shape["code"].as_str().map(str::to_string),
        });
    }
    let columns: Vec<String> = (0..result.column_count())
        .map(|i| result.column_name(i))
        .collect();
    let rows = (0..result.row_count())
        .map(|r| {
            (0..columns.len() as i64)
                .map(|col| normalize(result.cell(r, col)))
                .collect()
        })
        .collect();
    Outcome::Rows(Rows {
        columns,
        rows,
        query_type: Some(result.query_type()),
        namespace: Some(result.namespace()),
        counters: Some(counters_from_wire(&result.stats_json()).expect("the 11 counters")),
        notifications: Some(
            notification_codes(&result.notifications_json()).expect("notification codes"),
        ),
    })
}

#[test]
fn the_c_abi_answers_every_scenario_as_the_rust_api_does() {
    let reference = load_reference();
    let mut divergences = Vec::new();
    let mut ran = 0;
    for scenario in load_scenarios() {
        if scenario.deferred_on(SURFACE).is_some() {
            continue;
        }
        ran += 1;
        divergences.extend(compare(
            &scenario.id,
            SURFACE,
            reference_for(&reference, &scenario.id),
            &run(&scenario),
        ));
    }
    assert!(ran > 0, "no scenario ran on {}", SURFACE.name());
    if let Err(message) = judge(SURFACE, &divergences) {
        panic!("{message}");
    }
}

/// An absent value is told apart from a null one, and a cell out of range
/// is refused (ADR-1054; spec: The value walker).
#[test]
fn the_walker_refuses_an_absent_value_and_reads_a_null_one() {
    let session = Session::open();
    let (_, conn) = session.handles();
    let result = Res::run(conn, "RETURN {a: null} AS m", ptr::null());
    let map = result.cell(0, 0);
    assert_eq!(
        normalize(map),
        Val::Map([("a".to_string(), Val::Null)].into())
    );
    // A present key holding null is a NULL-kind handle; an absent key is no handle.
    assert_eq!(
        map.map_get("a").kind(),
        relate_value_kind::RELATE_V_NULL as i32
    );
    assert!(map.map_get_raw("zz").is_null());
    // A cell past the row or column range is no handle, and normalizing it is refused.
    for (row, col) in [(1, 0), (0, 1)] {
        let cell = result.cell(row, col);
        assert!(cell.0.is_null());
        assert!(std::panic::catch_unwind(|| normalize(cell)).is_err());
    }
}
