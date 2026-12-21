//! The ADR-0257 input caps pinned at exactly `N` (accepted) and `N + 1`
//! (refused with the typed syntax class) through `Database`, one table row
//! per construct: the query-text size and every recursive construct class
//! the parser and the front-end walkers depth-guard.
//!
//! The statement runs on a 2 MiB caller stack (tokio's worker default, the
//! size ADR-0259's 64 MiB query worker exists to make irrelevant), so a row
//! also proves the cap fires before any stack is spent. The module name
//! starts with `stack` on purpose: the `stack-release` CI lane runs
//! `cargo test -p relate --release --lib tests::stack`, which therefore
//! runs this table in the release profile, as ADR-0259 requires of the
//! ADR-0257 limit tests.
//!
//! `n` is the largest accepted count of the construct, which is the cap
//! minus the levels its enclosing clauses already occupy: the enclosing
//! `RETURN` expression takes one level, so 499 nested parentheses sit at
//! the 500 limit, while a label `!` chain starts a level later and reaches
//! 500, and a `COMBINE` source sits three levels in (497). The cap is one
//! number (500); the per-construct counts differ only by that fixed
//! offset, and each row pins its own.
//!
//! Adding a row: `docs/testing/cap-boundary.md`.

use crate::{error_info, Database, Error, ErrorStage};
use relate_error::SYNTAX_ERROR_CODE;
use relate_parser::parser::{MAX_NESTING_DEPTH, MAX_QUERY_BYTES};
use relate_test_support::cap_table::{assert_table_well_formed, judge, Expectation};
use relate_test_support::{run_with_stack, BIG_STACK_BYTES};

/// The caller stack every row runs on.
const CALLER_STACK_BYTES: usize = 2 * 1024 * 1024;

/// How a row proves that `N` is accepted.
#[derive(Clone, Copy)]
enum Accepts {
    /// The statement runs end to end.
    Execution,
    /// The statement parses; it is not run. Nested `EXISTS`/`COUNT`/`COLLECT`
    /// bodies plan in time exponential in their depth (REL8-3925), so a run
    /// at the cap never finishes; the two preview-gated forms (`COMBINE`, `DEFINE`)
    /// would stop at their feature gate. The depth guard fires in the
    /// parser, so the parse is where the cap is.
    Parse,
}

/// The refusal every row expects at `N + 1`.
#[derive(Clone, Copy, Debug)]
enum Refusal {
    /// The syntax class: `Error::Syntax` under the syntax error code, a
    /// compile-stage failure.
    TypedSyntax,
}

impl Refusal {
    fn matches(self, observed: &Result<(), Error>) -> bool {
        match (self, observed) {
            (Self::TypedSyntax, Err(error)) => {
                let info = error_info(error);
                matches!(error.unlocated(), Error::Syntax(_))
                    && info.neo4j_code == SYNTAX_ERROR_CODE
                    && info.stage == ErrorStage::Compile
            }
            (Self::TypedSyntax, Ok(())) => false,
        }
    }
}

struct Row {
    /// The construct whose count is the row's `n`, unique within the table.
    cap: &'static str,
    /// The largest accepted count of the construct.
    n: usize,
    /// The statement for a count of the construct.
    build: fn(usize) -> String,
    accepts: Accepts,
    expectation: Expectation<Refusal>,
}

fn rows() -> Vec<Row> {
    let row = |cap, n, build| Row {
        cap,
        n,
        build,
        accepts: Accepts::Execution,
        expectation: Expectation::Target(Refusal::TypedSyntax),
    };
    // A nesting construct's largest accepted count is the cap minus the
    // levels its enclosing clauses already occupy: 1 for the `RETURN`
    // expression around a parenthesised expression, 0 for a label chain
    // inside a node pattern, -1 for a subpath (the node pattern inside it
    // is not a level), 3 for a `COMBINE` source.
    let nesting_row = |cap, enclosing_levels: i64, build| {
        row(
            cap,
            (i64::from(MAX_NESTING_DEPTH) - enclosing_levels) as usize,
            build,
        )
    };
    let nesting_parse_row = |cap, enclosing_levels, build| Row {
        accepts: Accepts::Parse,
        ..nesting_row(cap, enclosing_levels, build)
    };
    vec![
        row("query text bytes (MAX_QUERY_BYTES)", MAX_QUERY_BYTES, |n| {
            let base = "RETURN 1";
            format!("{base}{}", " ".repeat(n - base.len()))
        }),
        nesting_row("nesting: parenthesised expression", 1, |n| {
            format!("RETURN {}1{}", "(".repeat(n), ")".repeat(n))
        }),
        nesting_row("nesting: NOT chain", 1, |n| {
            format!("RETURN {}true", "NOT ".repeat(n))
        }),
        nesting_row("nesting: unary minus chain", 1, |n| {
            format!("RETURN {}1", "- ".repeat(n))
        }),
        nesting_row("nesting: label `!` chain", 0, |n| {
            format!("MATCH (n:{}A) RETURN n", "!".repeat(n))
        }),
        nesting_row("nesting: label parentheses", 0, |n| {
            format!("MATCH (n:{}A{}) RETURN n", "(".repeat(n), ")".repeat(n))
        }),
        nesting_row("nesting: subpath pattern parentheses", -1, |n| {
            format!("MATCH {}a{} RETURN a", "(".repeat(n), ")".repeat(n))
        }),
        nesting_row("nesting: FOREACH", 1, |n| {
            format!(
                "{}CREATE (:A){}",
                "FOREACH (x IN [1] | ".repeat(n),
                ")".repeat(n)
            )
        }),
        nesting_row("nesting: value type (::LIST<...>)", 2, |n| {
            format!(
                "RETURN 1::{}INTEGER{} AS x",
                "LIST<".repeat(n),
                ">".repeat(n)
            )
        }),
        nesting_row("nesting: braced single query", 1, |n| {
            format!("{}RETURN 1 AS x{}", "{ ".repeat(n), " }".repeat(n))
        }),
        nesting_row("nesting: WHEN body", 1, |n| {
            format!(
                "{}RETURN 1 AS x{}",
                "WHEN true THEN { ".repeat(n),
                " }".repeat(n)
            )
        }),
        nesting_row("nesting: CALL subquery", 1, |n| {
            format!(
                "{}RETURN 1 AS x{} RETURN x",
                "CALL { ".repeat(n),
                " }".repeat(n)
            )
        }),
        nesting_row("nesting: list literal", 0, |n| {
            format!("RETURN {}1{}", "[".repeat(n), "]".repeat(n))
        }),
        nesting_row("nesting: map literal", 1, |n| {
            format!("RETURN {}1{}", "{a:".repeat(n), "}".repeat(n))
        }),
        nesting_row("nesting: CASE", 1, |n| {
            format!(
                "RETURN {}1{}",
                "CASE WHEN true THEN ".repeat(n),
                " END".repeat(n)
            )
        }),
        nesting_row("nesting: function call", 1, |n| {
            format!("RETURN {}1{}", "abs(".repeat(n), ")".repeat(n))
        }),
        nesting_row("nesting: UNION chain", 0, |n| {
            format!("RETURN 1 AS x{}", " UNION RETURN 1 AS x".repeat(n))
        }),
        nesting_row("nesting: NEXT chain", 0, |n| {
            format!("RETURN 1 AS x{}", " NEXT RETURN x".repeat(n))
        }),
        nesting_row("nesting: property chain", 0, |n| {
            format!("WITH {{a:null}} AS n RETURN n{}", ".a".repeat(n))
        }),
        nesting_parse_row("nesting: EXISTS subquery expression", 1, |n| {
            format!("RETURN {}1{}", "EXISTS { RETURN ".repeat(n), " }".repeat(n))
        }),
        nesting_parse_row("nesting: COUNT subquery expression", 1, |n| {
            format!("RETURN {}1{}", "COUNT { RETURN ".repeat(n), " }".repeat(n))
        }),
        nesting_parse_row("nesting: COLLECT subquery expression", 1, |n| {
            format!(
                "RETURN {}1{}",
                "COLLECT { RETURN ".repeat(n),
                " }".repeat(n)
            )
        }),
        nesting_parse_row("nesting: DEFINE PROCEDURE body", 1, |n| {
            format!(
                "{}RETURN 1 AS one{}",
                "DEFINE PROCEDURE f() { ".repeat(n),
                " }".repeat(n)
            )
        }),
        nesting_parse_row("nesting: COMBINE search source", 3, |n| {
            const SOURCE: &str = "VECTOR INDEX a FOR [1.0] LIMIT 10 WEIGHT 1.0";
            format!(
                "MATCH (node) SEARCH node IN ( {}COMBINE ( {SOURCE}, {SOURCE} ) USING WRRF{} ) \
                 RETURN node",
                "COMBINE ( ".repeat(n - 1),
                format!(" WEIGHT 1.0, {SOURCE} ) USING WRRF").repeat(n - 1)
            )
        }),
    ]
}

#[test]
fn every_input_cap_is_exact_at_n_and_refused_at_n_plus_1() {
    run_with_stack(CALLER_STACK_BYTES, || {
        let db = Database::open(":memory:").unwrap();
        let mut conn = db.connect().unwrap();
        for row in rows() {
            let at_n = (row.build)(row.n);
            let accepted = match row.accepts {
                Accepts::Execution => conn.query(&at_n).map(|_| ()).map_err(|e| format!("{e:?}")),
                Accepts::Parse => run_with_stack(BIG_STACK_BYTES, move || {
                    relate_parser::parse(&at_n)
                        .map(|_| ())
                        .map_err(|e| e.message)
                }),
            };
            assert!(
                accepted.is_ok(),
                "cap `{}` must accept N = {}: {:?}",
                row.cap,
                row.n,
                accepted.err()
            );
            let over = (row.build)(row.n + 1);
            if matches!(row.accepts, Accepts::Parse) {
                // A parse-level row must never reach planning with an
                // accepted N + 1: a regressed depth guard would plan an
                // exponential statement and hang. The parser decides first,
                // on the big stack, and the row fails here instead.
                let probe = over.clone();
                let parsed = run_with_stack(BIG_STACK_BYTES, move || {
                    relate_parser::parse(&probe).map(|_| ())
                });
                assert!(
                    parsed.is_err(),
                    "cap `{}` parsed N + 1 = {}: the depth guard regressed",
                    row.cap,
                    row.n + 1
                );
            }
            let observed = conn.query(&over).map(|_| ());
            judge(row.cap, &row.expectation, |refusal| {
                refusal.matches(&observed)
            });
        }
    });
}

#[test]
fn the_input_cap_table_is_well_formed() {
    let rows = rows();
    assert_table_well_formed(rows.iter().map(|row| (row.cap, &row.expectation)));
}
