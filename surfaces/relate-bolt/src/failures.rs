//! Bolt FAILURE rendering: the Neo4j status codes the server sends
//! (ADR-0307), the engine-error classification at the trust boundary
//! (ADR-0260) and the wire senders for FAILURE and IGNORED messages.
//!
//! ADR-0502 §2: the classification itself — the code, the stage, the
//! retryable verdict — is single-sourced in the engine
//! (`relate_error::error_info`); this module renders it onto the Bolt
//! wire. The engine-classification code constants live there too; the two
//! codes below are this transport's own (authentication and request
//! shape), never an engine error's.

use std::io::Write;

use relate_error::{client_message, error_info, log_internal_original};

use crate::packstream::{encode_error, try_struct_msg, DecodeLimit, Pack};

/// The `code` sent when authentication is required or fails (ADR-0126): the
/// Neo4j code drivers branch on.
pub(crate) const UNAUTHORIZED_CODE: &str = "Neo.ClientError.Security.Unauthorized";
pub(crate) const REQUEST_INVALID_CODE: &str = "Neo.ClientError.Request.Invalid";

/// The delay before a failed HELLO's Unauthorized FAILURE is sent
/// (ADR-0139): bounds online guessing of a preset credential to one attempt
/// per connection per second. A successful HELLO is answered immediately.
pub(crate) const FAILED_HELLO_DELAY_MS: u64 = 1000;

/// The worked example of the open-limit text: one row of three integer
/// fields costs about this many decoded bytes (the value-limit tests
/// bracket it between the over-budget and the admitted batches) ...
pub(crate) const EXAMPLE_ROW_DECODED_BYTES: usize = 230;
/// ... and this many rows make the example batch, whose size in MiB the
/// text derives from the two figures rather than restating it.
const EXAMPLE_ROWS: usize = 100_000;

/// The FAILURE text for a message over its decode limit: what was
/// measured, the limit, how the cost is counted, and what to do.
/// `at_least_bytes` is a lower bound — the decoder stops at the limit — so
/// the text says "at least" and rounds the figure down, never up.
pub(crate) fn decode_budget_message(
    at_least_bytes: usize,
    limit: DecodeLimit,
    wire_bytes: usize,
) -> String {
    const MIB: usize = 1024 * 1024;
    let limit_mib = limit.bytes() / MIB;
    let at_least_mib = at_least_bytes / MIB;
    let example_mib = (EXAMPLE_ROWS * EXAMPLE_ROW_DECODED_BYTES).div_ceil(MIB);
    let measured = format!(
        "Bolt message of {wire_bytes} bytes decodes to at least {at_least_mib} MiB of values, \
         over the per-message limit of {limit_mib} MiB"
    );
    match limit {
        DecodeLimit::PreAuth => format!(
            "{measured} that applies until the session is open (only a LOGON is accepted \
             before that, and it is a few kilobytes): authenticate first, then send the request."
        ),
        DecodeLimit::Open => format!(
            "{measured} (every value costs a fixed node plus its string bytes: a row of 3 \
             integer fields is about {EXAMPLE_ROW_DECODED_BYTES} bytes). Send fewer rows per \
             request: split the batch into smaller UNWIND chunks, for example {EXAMPLE_ROWS} \
             rows of 3 fields is about {example_mib} MiB."
        ),
    }
}

/// The two wire refusals the surface answers with a FAILURE instead of a
/// dropped connection. Each declares its Neo4j code, its GQL status entry
/// and its text once, here, so a FAILURE shape that carries `gql_status`
/// maps the class and never an unmapped fallback.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum RefusalClass {
    /// A request whose values nest past the engine's value depth.
    RequestTooNested,
    /// A message whose payload passes the wire cap.
    MessageTooLarge,
}

impl RefusalClass {
    /// Every class, for the table-completeness test.
    #[cfg(test)]
    pub(crate) const ALL: [Self; 2] = [Self::RequestTooNested, Self::MessageTooLarge];

    /// The Neo4j code: a ClientError, which drivers do not retry.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::RequestTooNested | Self::MessageTooLarge => REQUEST_INVALID_CODE,
        }
    }

    /// The GQL status and its description, as the status table reads them.
    /// Pinned for every class by the table-completeness test; the FAILURE
    /// shape that carries `gql_status` consumes it on the wire.
    #[cfg(test)]
    pub(crate) const fn gql(self) -> (&'static str, &'static str) {
        match self {
            Self::RequestTooNested | Self::MessageTooLarge => {
                ("42000", "error: syntax error or access rule violation")
            }
        }
    }

    /// The FAILURE message: the limit, and what to do.
    pub(crate) fn message(self) -> String {
        match self {
            Self::RequestTooNested => format!(
                "Bolt request too nested: a value nests more than {} levels. \
                 Flatten the parameter or send a shallower value.",
                relate::MAX_VALUE_DEPTH
            ),
            Self::MessageTooLarge => format!(
                "Bolt message too large: it exceeds the limit of {} bytes. \
                 Split the request into smaller messages; the connection closes after this reply.",
                relate_core::MAX_WIRE_MESSAGE_BYTES
            ),
        }
    }
}

pub(crate) fn failure_metadata(code: &str, message: &str) -> Vec<(Pack, Pack)> {
    vec![
        (Pack::String("code".into()), Pack::String(code.into())),
        (Pack::String("message".into()), Pack::String(message.into())),
    ]
}

pub(crate) fn send_failure_with_code<W: Write>(
    stream: &mut W,
    code: &str,
    message: &str,
) -> Result<(), std::io::Error> {
    stream.write_all(
        &try_struct_msg(0x7F, vec![Pack::Map(failure_metadata(code, message))])
            .map_err(encode_error)?,
    )
}

/// The workspace-limit outcome of `e`, when it is one.
///
/// The same split HTTP reads from `metrics.retryable`: retryable when
/// the pool was busy, non-retryable when the statement cannot fit an
/// empty pool. Graph capacity and `writer-draining` are not this limit.
pub(crate) fn workspace_refusal(e: &relate::Error) -> Option<crate::protocol::QueryOutcome> {
    match e.unlocated() {
        relate::Error::ResourceLimit {
            name, retryable, ..
        } if *name == relate::Error::CONCURRENT_LOGICAL_WORKSPACE_LIMIT => Some(if *retryable {
            crate::protocol::QueryOutcome::RetryableRefusal
        } else {
            crate::protocol::QueryOutcome::NonRetryableRefusal
        }),
        _ => None,
    }
}

/// Send the FAILURE for an engine error (ADR-0307): the code and the
/// message both come from the engine's one classification (ADR-0502 §2) —
/// [`ErrorInfo::client_message`] carries the caller-facing classes' Display
/// text and genericizes the internal class (ADR-0260,
/// OPLANE_REQ-00340359), so this boundary holds neither a classification
/// nor a message-exposure table of its own; the internal class's original
/// is logged server-side (Bolt is its own process, stderr is the server
/// log). The engine-classification stage that decides which message an
/// engine error fails — the RUN for a compile-class error, the first PULL
/// or DISCARD for a runtime-class one (ADR-0319) — is `error_info`'s
/// stage, read directly by `fails_run` (in `results`).
pub(crate) fn send_engine_failure<W: Write>(
    stream: &mut W,
    e: &relate::Error,
) -> Result<(), std::io::Error> {
    let info = error_info(e);
    log_internal_original(e, "bolt");
    let mut metadata = failure_metadata(info.neo4j_code, &client_message(e));
    // ADR-0824: a located error's resolved position rides the metadata as a
    // structured map beside the message's `(line L, column C (offset: O))`
    // suffix; absent for an unlocated error.
    if let Some(p) = e.position() {
        let int = |n: usize| Pack::Int(i64::try_from(n).expect("a statement position fits i64"));
        metadata.push((
            Pack::String("position".into()),
            Pack::Map(vec![
                (Pack::String("line".into()), int(p.line)),
                (Pack::String("column".into()), int(p.column)),
                (Pack::String("offset".into()), int(p.offset)),
            ]),
        ));
    }
    stream.write_all(&try_struct_msg(0x7F, vec![Pack::Map(metadata)]).map_err(encode_error)?)
}

pub(crate) fn send_ignored<W: Write>(stream: &mut W) -> Result<(), std::io::Error> {
    stream.write_all(&try_struct_msg(0x7E, vec![]).map_err(encode_error)?)
}

#[cfg(test)]
#[path = "failures_tests.rs"]
mod tests;
