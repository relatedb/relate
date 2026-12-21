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
//! `n` is the largest accepted count of the construct; the cap is one number
//! (500) and the per-construct counts differ only by the fixed offset
//! `nested` derives, which each row names.
//!
//! Adding a row: `docs/testing/cap-boundary.md`.

use crate::{
    error_info, Connection, Database, Error, ErrorStage, OpenOptions, PreviewFeature,
    PreviewFeatures, Value,
};
use relate_error::SYNTAX_ERROR_CODE;
use relate_parser::parser::{MAX_NESTING_DEPTH, MAX_QUERY_BYTES};
use relate_test_support::cap_table::{assert_table_well_formed, judge, Expectation};
use relate_test_support::run_with_stack;
use relate_test_support::values::wrapped_in_lists;

/// The caller stack every row runs on.
const CALLER_STACK_BYTES: usize = 2 * 1024 * 1024;

/// What a row's statement at `N` must return, besides running end to end.
#[derive(Clone, Copy)]
enum Answer {
    /// Any successful result.
    Any,
    /// One row, one column, equal to the value this builds for the row's `n`.
    Scalar(fn(usize) -> Value),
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
    answer: Answer,
    /// Statements run before the row's probes.
    setup: &'static [&'static str],
    expectation: Expectation<Refusal>,
}

impl Row {
    /// A row that only needs `N` to run, with the target refusal at `N + 1`.
    fn new(cap: &'static str, n: usize, build: fn(usize) -> String) -> Self {
        Self {
            cap,
            n,
            build,
            answer: Answer::Any,
            setup: &[],
            expectation: Expectation::Target(Refusal::TypedSyntax),
        }
    }

    /// The one value `N` must return.
    fn answering(self, expected: fn(usize) -> Value) -> Self {
        Self {
            answer: Answer::Scalar(expected),
            ..self
        }
    }

    /// Statements that build the fixture only this construct needs; each
    /// row runs on its own fresh store.
    fn with_setup(self, setup: &'static [&'static str]) -> Self {
        Self { setup, ..self }
    }
}

/// The one place the per-construct counts are derived: the largest
/// accepted count of a nesting construct is `MAX_NESTING_DEPTH + 1` minus
/// the levels that sit at or above its first level. A parenthesised
/// expression occupies 2 (the enclosing `RETURN` expression and its own
/// first level), a label chain inside a node pattern 1, a subpath 0 (the
/// node pattern inside it is not a level, so `N` is one above the cap), a
/// `COMBINE` source 4.
fn nested(occupied_levels: usize) -> usize {
    MAX_NESTING_DEPTH as usize + 1 - occupied_levels
}

fn rows() -> Vec<Row> {
    vec![
        Row::new("query text bytes (MAX_QUERY_BYTES)", MAX_QUERY_BYTES, |n| {
            let base = "RETURN 1";
            format!("{base}{}", " ".repeat(n - base.len()))
        }),
        Row::new("nesting: parenthesised expression", nested(2), |n| {
            format!("RETURN {}1{}", "(".repeat(n), ")".repeat(n))
        }),
        Row::new("nesting: NOT chain", nested(2), |n| {
            format!("RETURN {}true", "NOT ".repeat(n))
        }),
        Row::new("nesting: unary minus chain", nested(2), |n| {
            format!("RETURN {}1", "- ".repeat(n))
        }),
        Row::new("nesting: label `!` chain", nested(1), |n| {
            format!("MATCH (n:{}A) RETURN n", "!".repeat(n))
        }),
        Row::new("nesting: label parentheses", nested(1), |n| {
            format!("MATCH (n:{}A{}) RETURN n", "(".repeat(n), ")".repeat(n))
        }),
        Row::new("nesting: subpath pattern parentheses", nested(0), |n| {
            format!("MATCH {}a{} RETURN a", "(".repeat(n), ")".repeat(n))
        }),
        Row::new("nesting: FOREACH", nested(2), |n| {
            format!(
                "{}CREATE (:A){}",
                "FOREACH (x IN [1] | ".repeat(n),
                ")".repeat(n)
            )
        }),
        Row::new("nesting: value type (::LIST<...>)", nested(3), |n| {
            format!(
                "RETURN 1::{}INTEGER{} AS x",
                "LIST<".repeat(n),
                ">".repeat(n)
            )
        }),
        Row::new("nesting: braced single query", nested(2), |n| {
            format!("{}RETURN 1 AS x{}", "{ ".repeat(n), " }".repeat(n))
        }),
        Row::new("nesting: WHEN body", nested(2), |n| {
            format!(
                "{}RETURN 1 AS x{}",
                "WHEN true THEN { ".repeat(n),
                " }".repeat(n)
            )
        }),
        Row::new("nesting: CALL subquery", nested(2), |n| {
            format!(
                "{}RETURN 1 AS x{} RETURN x",
                "CALL { ".repeat(n),
                " }".repeat(n)
            )
        }),
        Row::new("nesting: list literal", nested(1), |n| {
            format!("RETURN {}1{}", "[".repeat(n), "]".repeat(n))
        }),
        Row::new("nesting: map literal", nested(2), |n| {
            format!("RETURN {}1{}", "{a:".repeat(n), "}".repeat(n))
        }),
        Row::new("nesting: CASE", nested(2), |n| {
            format!(
                "RETURN {}1{}",
                "CASE WHEN true THEN ".repeat(n),
                " END".repeat(n)
            )
        }),
        Row::new("nesting: function call", nested(2), |n| {
            format!("RETURN {}1{}", "abs(".repeat(n), ")".repeat(n))
        }),
        Row::new("nesting: UNION chain", nested(1), |n| {
            format!("RETURN 1 AS x{}", " UNION RETURN 1 AS x".repeat(n))
        }),
        Row::new("nesting: NEXT chain", nested(1), |n| {
            format!("RETURN 1 AS x{}", " NEXT RETURN x".repeat(n))
        }),
        Row::new("nesting: property chain", nested(1), |n| {
            format!("WITH {{a:null}} AS n RETURN n{}", ".a".repeat(n))
        }),
        Row::new("nesting: EXISTS subquery expression", nested(2), |n| {
            format!("RETURN {}1{}", "EXISTS { RETURN ".repeat(n), " }".repeat(n))
        })
        .answering(|_| Value::Bool(true)),
        Row::new("nesting: COUNT subquery expression", nested(2), |n| {
            format!("RETURN {}1{}", "COUNT { RETURN ".repeat(n), " }".repeat(n))
        })
        .answering(|_| Value::Int(1)),
        Row::new("nesting: COLLECT subquery expression", nested(2), |n| {
            format!(
                "RETURN {}1{}",
                "COLLECT { RETURN ".repeat(n),
                " }".repeat(n)
            )
        })
        .answering(|n| wrapped_in_lists(Value::Int(1), n)),
        Row::new("nesting: DEFINE PROCEDURE body", nested(2), |n| {
            format!(
                "{}RETURN 1 AS one{}",
                // One name per level: a callable name is defined once.
                (0..n)
                    .map(|level| format!("DEFINE PROCEDURE f{level}() {{ "))
                    .collect::<String>(),
                // A definition is followed by the query it serves, so every
                // level closes with one.
                " } RETURN 1 AS one".repeat(n)
            )
        })
        .answering(|_| Value::Int(1)),
        Row::new("nesting: COMBINE search source", nested(4), |n| {
            const SOURCE: &str = "VECTOR INDEX a FOR [1.0] LIMIT 10 WEIGHT 1.0";
            format!(
                "MATCH (node) SEARCH node IN ( {}COMBINE ( {SOURCE}, {SOURCE} ) USING WRRF{} ) \
                 RETURN count(node) AS found",
                "COMBINE ( ".repeat(n - 1),
                format!(" WEIGHT 1.0, {SOURCE} ) USING WRRF").repeat(n - 1)
            )
        })
        .answering(|_| Value::Int(1))
        // The one node every source finds: the sources name this index.
        .with_setup(&[
            "CREATE VECTOR INDEX a FOR (n:V) ON (n.e) OPTIONS {indexConfig: \
             {`vector.dimensions`: 1, `vector.similarity_function`: 'euclidean'}}",
            "CREATE (:V {e: [1.0]})",
        ]),
    ]
}

/// Run the row's statement at `N` and check it against its `answer`.
fn assert_accepts_n(conn: &mut Connection, row: &Row) {
    let result = conn
        .query(&(row.build)(row.n))
        .unwrap_or_else(|e| panic!("cap `{}` must accept N = {}: {e:?}", row.cap, row.n));
    if let Answer::Scalar(expected) = row.answer {
        let expected = expected(row.n);
        assert!(
            matches!(result.rows.as_slice(), [one] if one.as_slice() == [expected.clone()]),
            "cap `{}` at N = {} must return {expected:?}: got {:?}",
            row.cap,
            row.n,
            result.rows
        );
    }
}

#[test]
fn every_input_cap_is_exact_at_n_and_refused_at_n_plus_1() {
    run_with_stack(CALLER_STACK_BYTES, || {
        for row in rows() {
            let db = Database::open_with(
                ":memory:",
                OpenOptions {
                    // The two preview-gated constructs (ADR-0371), through the
                    // typed field: no process-environment mutation.
                    preview: PreviewFeatures::none()
                        .with_feature(PreviewFeature::HybridSearch)
                        .with_feature(PreviewFeature::LocalCallables),
                    ..Default::default()
                },
            )
            .unwrap();
            let mut conn = db.connect().unwrap();
            for statement in row.setup {
                conn.query(statement).unwrap();
            }
            assert_accepts_n(&mut conn, &row);
            let observed = conn.query(&(row.build)(row.n + 1)).map(|_| ());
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
