//! The streaming POINT nearest operator's executor (ADR-1085), split from the
//! operator dispatcher to keep that file within the source-size budget.

use std::collections::BTreeMap;

use relate_core::{Result, Value};

use super::plan::{LookupKey, NearestTie, OpenedWalks, SlotValue};
use crate::consumer::BatchFlow;
use crate::overlay::ExecGraph;

/// Stream the POINT index in distance order into `out_slot` (ADR-1085). A
/// view or data shape the exact walk cannot serve (a pinned snapshot, a
/// non-Cartesian-2D origin, no built pair) or a tree that runs out before the
/// page fills (the remaining rows have a null distance) declines the whole
/// statement — the interpreter's ordinary plan answers every such case
/// identically.
#[allow(clippy::too_many_arguments)]
pub(super) fn stream_point_nearest(
    view: &ExecGraph<'_>,
    walks: &OpenedWalks<'_>,
    label: &str,
    key: &str,
    origin: &relate_ir::Expr,
    tie: &NearestTie,
    seek_hint: Option<&(Box<str>, LookupKey)>,
    out_slot: u16,
    params: &BTreeMap<String, Value>,
    frame: &mut [SlotValue],
    on_slot: &mut dyn FnMut(&[SlotValue]) -> Result<BatchFlow>,
) -> Result<BatchFlow> {
    // The write epoch is read before the exact-view check: the walk's own
    // post-drain and under-guard checks compare against this epoch, so a
    // write landing between the two is caught, never half-observed.
    let epoch = view.base().write_epoch_snapshot();
    // The walk reads the index at the exact latest snapshot: a pinned older
    // snapshot or a write window has no tree that answers it (ADR-0018).
    if !view.sees_exact_base_stats() {
        walks.decline();
        return Ok(BatchFlow::Continue);
    }
    let Some(lid) = view.base().label_id(label) else {
        walks.decline();
        return Ok(BatchFlow::Continue);
    };
    let Some(kid) = view.base().nearest_point_pair(lid, key) else {
        walks.decline();
        return Ok(BatchFlow::Continue);
    };
    // A malformed or non-point origin (including a missing parameter) is
    // declined, never raised here: the interpreter decides whether the
    // statement evaluates it at all.
    let origin = match crate::eval::eval(view, &crate::row::Row::new(), origin, params) {
        Ok(Value::Point(origin)) => origin,
        _ => {
            walks.decline();
            return Ok(BatchFlow::Continue);
        }
    };
    // Price the one equality the clause also carries: the walk reads about
    // one node per page row, a seek reads its equality bucket, so a bucket
    // smaller than the page makes the interpreter's seek plan cheaper.
    if let Some((hint_key, lookup)) = seek_hint {
        if let Ok(want) = lookup.resolve(params) {
            let bucket = view.equality_bucket_len(label, hint_key, &want);
            if bucket < walks.page().unwrap_or(0) {
                walks.decline();
                return Ok(BatchFlow::Continue);
            }
        }
    }
    let tie = match tie {
        NearestTie::NodeId => None,
        NearestTie::Prop((name, _)) => name.with_str(|text| view.base().prop_key_id(text)),
    };
    let mut on_leaf = |id: relate_core::NodeId| -> Result<BatchFlow> {
        view.cancel_tick()?;
        frame[out_slot as usize] = SlotValue::Node(id);
        on_slot(frame)
    };
    let request = crate::graph::NearestRequest {
        lid,
        kid,
        ts: view.snapshot_ts(),
        origin: &origin,
        tie,
        epoch,
    };
    let outcome = crate::ctx::phase_seek(|| view.base().stream_nearest(request, &mut on_leaf))?;
    match outcome {
        crate::graph::NearestOutcome::Stopped => Ok(BatchFlow::Stop),
        crate::graph::NearestOutcome::Exhausted | crate::graph::NearestOutcome::Declined => {
            walks.decline();
            Ok(BatchFlow::Continue)
        }
    }
}
