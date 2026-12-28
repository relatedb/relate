//! The C ABI hands out owned handles (database, connection, params, result,
//! error string); a handle the caller frees must give back everything it
//! took (ADR-1062). This binary drives the exported `relate_*` symbols the
//! way a client does, in a loop, under the counting allocator, and fails
//! when live heap bytes keep growing across rounds of the same work.
//!
//! One `#[test]`, because the counting allocator is process-global: a second
//! test thread would add its own allocations to every reading.
//!
//! A cycle that leaks a handle grows every round by the same amount, so the
//! gate judges a series by the smaller of its two half-lifts (a one-time
//! table step moves only one half; a leak moves both). The warm-up fills the
//! plan cache, interned names and the statement pool before the first
//! reading.

use std::ffi::{c_char, c_void, CString};
use std::ptr;

use relate_test_support::counting_alloc::{
    assert_seeded_leak_reads_red, growth, live_series, Counting, FLAT_BUDGET,
};

// Link the crate whose `#[no_mangle]` symbols the declarations below name.
extern crate relate_ffi;

#[global_allocator]
static ALLOC: Counting = Counting;

/// `RELATE_OK` of `include/relate.h`.
const OK: i32 = 0;

// A hand mirror of the header prototypes this binary drives; the drift
// guard `the_mirror_matches_the_header` fails when one is renamed or
// changes arity.
extern "C" {
    fn relate_database_open(
        uri: *const c_char,
        out: *mut *mut c_void,
        err: *mut *mut c_char,
    ) -> i32;
    fn relate_database_close(db: *mut c_void) -> i32;
    fn relate_connect_namespace(
        db: *mut c_void,
        name: *const c_char,
        out: *mut *mut c_void,
        err: *mut *mut c_char,
    ) -> i32;
    fn relate_disconnect(conn: *mut c_void) -> i32;
    fn relate_query_params(
        conn: *mut c_void,
        cypher: *const c_char,
        params: *const c_void,
        out: *mut *mut c_void,
        err: *mut *mut c_char,
    ) -> i32;
    fn relate_result_is_error(result: *mut c_void) -> u8;
    fn relate_row_count(result: *mut c_void) -> i64;
    fn relate_destroy_result(result: *mut c_void);
    fn relate_free_string(s: *mut c_char);
    fn relate_params_new() -> *mut c_void;
    fn relate_params_free(p: *mut c_void);
    fn relate_params_put_string(
        p: *mut c_void,
        name: *const c_char,
        v: *const c_char,
        len: usize,
        err: *mut *mut c_char,
    ) -> i32;
}

const MIRRORED: [(&str, usize); 12] = [
    ("relate_database_open", 3),
    ("relate_database_close", 1),
    ("relate_connect_namespace", 4),
    ("relate_disconnect", 1),
    ("relate_query_params", 5),
    ("relate_result_is_error", 1),
    ("relate_row_count", 1),
    ("relate_destroy_result", 1),
    ("relate_free_string", 1),
    ("relate_params_new", 0),
    ("relate_params_free", 1),
    ("relate_params_put_string", 5),
];

fn c(s: &str) -> CString {
    CString::new(s).expect("test strings carry no NUL")
}

/// A database handle with a connection, both closed on drop.
struct Session {
    db: *mut c_void,
    conn: *mut c_void,
}

impl Session {
    fn open() -> Session {
        let mut db = ptr::null_mut();
        let uri = c(":memory:");
        // SAFETY: `uri` is NUL-terminated and outlives the call; `db` is a valid out-param.
        let st = unsafe { relate_database_open(uri.as_ptr(), &mut db, ptr::null_mut()) };
        assert_eq!(st, OK, "relate_database_open");
        let mut conn = ptr::null_mut();
        // SAFETY: `db` is the live handle opened above; a NULL name selects the default namespace.
        let st = unsafe { relate_connect_namespace(db, ptr::null(), &mut conn, ptr::null_mut()) };
        assert_eq!(st, OK, "relate_connect_namespace");
        Session { db, conn }
    }

    /// Run `cypher` (with optional `params`), free the result, and return how many rows it held.
    /// A statement the engine refused panics: the cycles that expect a refusal use `refused`.
    fn rows(&self, cypher: &str, params: *const c_void) -> i64 {
        let (failed, rows) = self.run(cypher, params);
        assert!(!failed, "the statement ran: `{cypher}`");
        rows
    }

    /// Run `cypher`, free the result, and return whether it failed and how many rows it held.
    fn run(&self, cypher: &str, params: *const c_void) -> (bool, i64) {
        let q = c(cypher);
        let mut result = ptr::null_mut();
        // SAFETY: `conn` is live; `q` is NUL-terminated; `params` is NULL or a live builder; `result` is a valid out-param.
        let st = unsafe {
            relate_query_params(self.conn, q.as_ptr(), params, &mut result, ptr::null_mut())
        };
        assert_eq!(
            st, OK,
            "relate_query_params carries a statement failure on the result: `{cypher}`"
        );
        // SAFETY: `result` is the live handle `relate_query_params` just filled.
        let failed = unsafe { relate_result_is_error(result) } != 0;
        // SAFETY: `result` is the same live handle; an error result holds no rows.
        let rows = unsafe { relate_row_count(result) };
        // SAFETY: `result` is destroyed exactly once and not used after.
        unsafe { relate_destroy_result(result) };
        (failed, rows)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: both handles are live, owned by this value, and freed once, connection first.
        unsafe {
            relate_disconnect(self.conn);
        }
        // SAFETY: see above; the database outlives its connection by one statement.
        unsafe {
            relate_database_close(self.db);
        }
    }
}

/// One named loop body: the work a client repeats.
struct Case {
    name: &'static str,
    /// Called once, outside the measurement, to build what the body reuses.
    setup: fn() -> Session,
    body: fn(&Session),
}

fn plain() -> Session {
    Session::open()
}

fn loaded() -> Session {
    let s = Session::open();
    assert_eq!(
        s.rows("UNWIND range(1, 1000) AS i CREATE (:N {p: i})", ptr::null()),
        0
    );
    s
}

const CASES: [Case; 5] = [
    Case {
        name: "open and close a database",
        setup: plain,
        body: |_| drop(Session::open()),
    },
    Case {
        name: "connect and disconnect",
        setup: plain,
        body: |s| {
            let mut conn = ptr::null_mut();
            // SAFETY: `s.db` is live; a NULL name selects the default namespace; `conn` is a valid out-param.
            let st =
                unsafe { relate_connect_namespace(s.db, ptr::null(), &mut conn, ptr::null_mut()) };
            assert_eq!(st, OK);
            // SAFETY: `conn` is the live handle just connected, freed once.
            assert_eq!(unsafe { relate_disconnect(conn) }, OK);
        },
    },
    Case {
        name: "query and destroy the result",
        setup: loaded,
        body: |s| {
            // 1000 seeded nodes, p = 1..=1000: 142 of them are multiples of 7.
            let rows = s.rows("MATCH (n:N) WHERE n.p % 7 = 0 RETURN n.p, n", ptr::null());
            assert_eq!(rows, 142);
        },
    },
    Case {
        name: "bind a parameter",
        setup: loaded,
        body: |s| {
            // SAFETY: a fresh builder, freed below.
            let p = unsafe { relate_params_new() };
            let (name, v) = (c("v"), "42");
            // SAFETY: `p` is live; `name` is NUL-terminated; `v` is `len` bytes.
            let st = unsafe {
                relate_params_put_string(
                    p,
                    name.as_ptr(),
                    v.as_ptr().cast(),
                    v.len(),
                    ptr::null_mut(),
                )
            };
            assert_eq!(st, OK);
            assert_eq!(
                s.rows("MATCH (n:N) WHERE toString(n.p) = $v RETURN n", p),
                1
            );
            // SAFETY: `p` is freed once and not used after.
            unsafe { relate_params_free(p) };
        },
    },
    Case {
        name: "a failing statement and its error string",
        setup: plain,
        body: |s| {
            assert_eq!(s.run("THIS IS NOT CYPHER", ptr::null()), (true, 0));
            let q = c("RETURN 1");
            let mut err: *mut c_char = ptr::null_mut();
            // SAFETY: a NULL connection is a refused call that fills `err`; `q` is NUL-terminated.
            let st = unsafe {
                relate_query_params(
                    ptr::null_mut(),
                    q.as_ptr(),
                    ptr::null(),
                    &mut ptr::null_mut(),
                    &mut err,
                )
            };
            assert_ne!(st, OK);
            // SAFETY: `err` is the caller-owned string the refusal filled, freed once.
            unsafe { relate_free_string(err) };
        },
    },
];

const WARM: usize = 40;
const ROUNDS: usize = 8;
const CYCLES_PER_ROUND: usize = 100;

/// Live bytes after each round of `CYCLES_PER_ROUND` cycles of `body`.
fn series(setup: fn() -> Session, body: &dyn Fn(&Session)) -> Vec<i64> {
    let s = setup();
    live_series(WARM, ROUNDS, CYCLES_PER_ROUND, || body(&s))
}

fn the_mirror_matches_the_header() {
    let header =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/include/relate.h")).unwrap();
    // Prototypes are the header's non-comment lines; the doc comments mention names too.
    let code = header
        .lines()
        .filter(|l| !l.trim_start().starts_with(['*', '/']))
        .collect::<Vec<_>>()
        .join(" ");
    for (name, arity) in MIRRORED {
        let at = code
            .find(&format!("{name}("))
            .unwrap_or_else(|| panic!("{name} is not in relate.h"));
        let rest = &code[at + name.len() + 1..];
        let args = &rest[..rest.find(')').expect("a prototype closes")];
        let n = match args.trim() {
            "" | "void" => 0,
            a => a.matches(',').count() + 1,
        };
        assert_eq!(
            n, arity,
            "{name} changed arity in relate.h: update the mirror"
        );
    }
}

const FIX: &str = "A C ABI handle cycle keeps memory after every handle was freed (ADR-1062). \
Fix what the call retains (a Box that is never reclaimed, a result or string the destroy call skips, a connection \
the close leaves registered); never raise FLAT_BUDGET or drop a case to pass. A leak you cannot fix is escalated \
to the human driver with this output.";

#[test]
fn handles_return_what_they_take() {
    the_mirror_matches_the_header();
    assert_seeded_leak_reads_red(WARM, ROUNDS, CYCLES_PER_ROUND);
    let mut failures = Vec::new();
    for case in &CASES {
        let readings = series(case.setup, &case.body);
        let g = growth(&readings);
        eprintln!(
            "{}: growth {g} B over {ROUNDS} rounds of {CYCLES_PER_ROUND} cycles",
            case.name
        );
        if g > FLAT_BUDGET {
            failures.push(format!(
                "{}: grew {g} B (budget {FLAT_BUDGET} B), readings {readings:?}",
                case.name
            ));
        }
    }
    assert!(failures.is_empty(), "{}\n{FIX}", failures.join("\n"));
}
