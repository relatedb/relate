//! Golden wire shape of the four cap refusals the engine raises as bare
//! text payloads: value depth, traversal depth, query size and nesting
//! depth. Each is pinned at `N + 1` by the exact message text, the Neo4j
//! code, the GQLSTATUS, the stage and the text a trust boundary shows
//! (`client_message`). The shape is the public error contract: a change to
//! how these refusals are classified internally must leave every line
//! here byte-identical.

use crate::common;

use relate::{
    binding_error_metadata, error_info, Error, ErrorInfo, ErrorStage, MAX_TRAVERSAL_DEPTH,
    MAX_VALUE_DEPTH,
};
use relate_error::client_message;
use relate_model::limits::{LimitId, RefusalStage};
use relate_parser::parser::{MAX_NESTING_DEPTH, MAX_QUERY_BYTES};

const SYNTAX_CODE: &str = "Neo.ClientError.Statement.SyntaxError";
const SEMANTIC_CODE: &str = "Neo.ClientError.Statement.SemanticError";

/// What a surface shows for one refusal.
struct Golden {
    /// The first line of the engine's Display text.
    message_head: &'static str,
    /// The first line of what a trust boundary shows (`client_message`):
    /// the headline with the position suffix a located error carries.
    client_head: &'static str,
    /// The engine's one classification: code, GQLSTATUS, stage, retryable.
    info: ErrorInfo,
    /// The C ABI / language bindings' `(kind, class)` pair.
    binding: (&'static str, &'static str),
}

/// The limits table records how this limit's refusal classifies today
/// (ADR-0996): the row and the engine must agree.
fn assert_row(id: LimitId, golden: &Golden) {
    let refusal = id.row().refusal.expect("the row records its refusal");
    assert_eq!(golden.info.gql_status, refusal.gql_status, "{}", id.name());
    let stage = match golden.info.stage {
        ErrorStage::Compile => RefusalStage::Compile,
        ErrorStage::Runtime => RefusalStage::Runtime,
        other @ ErrorStage::Internal => panic!("{other:?} is not a limit refusal stage"),
    };
    assert_eq!(stage, refusal.stage, "{}", id.name());
}

fn assert_golden(error: &Error, golden: &Golden) {
    assert_eq!(error_info(error), golden.info, "{error}");
    let message = error.to_string();
    let head = message.lines().next().expect("a message line");
    assert_eq!(head, golden.message_head);
    assert_eq!(binding_error_metadata(error), golden.binding);
    let shown = client_message(error);
    assert_eq!(shown.lines().next().unwrap(), golden.client_head);
}

#[test]
fn traversal_depth_refusal_wire_shape() {
    let error = common::fixtures::connection()
        .query(&format!(
            "MATCH (a)-[*1..{}]->(b) RETURN count(*) AS n",
            u64::from(MAX_TRAVERSAL_DEPTH) + 1
        ))
        .unwrap_err();
    let golden = Golden {
            message_head: "syntax error: TraversalDepthExceeded: This query allows paths up to 501 hops. This is a safety limit protecting against excessive traversal (not a database limit) — lower the path bound, or raise the traversal-depth limit (up to 10000).",
            client_head: "syntax error: TraversalDepthExceeded: This query allows paths up to 501 hops. This is a safety limit protecting against excessive traversal (not a database limit) — lower the path bound, or raise the traversal-depth limit (up to 10000).",
            info: ErrorInfo {
                neo4j_code: SYNTAX_CODE,
                gql_status: "42N06",
                stage: ErrorStage::Compile,
                retryable: false,
            },
            binding: ("SyntaxError", "SyntaxError"),
    };
    assert_golden(&error, &golden);
    assert_row(LimitId::TraversalDepth, &golden);
}

#[test]
fn value_depth_refusal_wire_shape() {
    let error = common::fixtures::connection()
        .query(&format!(
            "RETURN reduce(acc = [], x IN range(1, {MAX_VALUE_DEPTH}) | [acc]) AS r"
        ))
        .unwrap_err();
    let golden = Golden {
            message_head: "ValueDepthExceeded: value nesting exceeds 500 levels; container nesting compounds per level (security limit).",
            client_head: "ValueDepthExceeded: value nesting exceeds 500 levels; container nesting compounds per level (security limit).",
            info: ErrorInfo {
                neo4j_code: SEMANTIC_CODE,
                gql_status: "42000",
                stage: ErrorStage::Runtime,
                retryable: false,
            },
            binding: ("SemanticError", "SemanticError"),
    };
    assert_golden(&error, &golden);
    assert_row(LimitId::ValueDepth, &golden);
}

#[test]
fn query_size_refusal_wire_shape() {
    let error = common::fixtures::connection()
        .query(&format!("RETURN 1{}", " ".repeat(MAX_QUERY_BYTES)))
        .unwrap_err();
    let golden = Golden {
            message_head: "syntax error: query text of 4194312 bytes exceeds the maximum query size of 4194304 bytes",
            client_head: "syntax error: query text of 4194312 bytes exceeds the maximum query size of 4194304 bytes",
            info: ErrorInfo {
                neo4j_code: SYNTAX_CODE,
                gql_status: "42N06",
                stage: ErrorStage::Compile,
                retryable: false,
            },
            binding: ("SyntaxError", "SyntaxError"),
    };
    assert_golden(&error, &golden);
    assert_row(LimitId::QueryTextBytes, &golden);
}

#[test]
fn nesting_depth_refusal_wire_shape() {
    // A hundred levels past the limit; the head text below pins the column.
    const DEEP: usize = MAX_NESTING_DEPTH as usize + 100;
    let error = common::fixtures::connection()
        .query(&format!("RETURN {}1{}", "(".repeat(DEEP), ")".repeat(DEEP)))
        .unwrap_err();
    let golden = Golden {
            message_head: "syntax error: parse error: maximum nesting depth of 500 exceeded",
            client_head: "syntax error: parse error: maximum nesting depth of 500 exceeded (line 1, column 508 (offset: 507))",
            info: ErrorInfo {
                neo4j_code: SYNTAX_CODE,
                gql_status: "42N06",
                stage: ErrorStage::Compile,
                retryable: false,
            },
            binding: ("SyntaxError", "SyntaxError"),
    };
    assert_golden(&error, &golden);
    assert_row(LimitId::NestingDepth, &golden);
}
